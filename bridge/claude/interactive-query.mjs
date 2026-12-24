import { randomUUID } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { StringDecoder } from "node:string_decoder";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { spawnHidden } from "./child-process.mjs";
import {
  INTERACTIVE_LOGIN,
  INTERACTIVE_TRUST,
  interactiveEnv,
  ptyError,
  resolvePtyPython,
} from "./interactive-env.mjs";
import { stopTextHash } from "./interactive-hook.mjs";

const HOST = fileURLToPath(new URL("../agy/agy-pty.py", import.meta.url));
const HOOK = fileURLToPath(new URL("./interactive-hook.mjs", import.meta.url));
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const MAX_LOG_BYTES = 64 * 1024 * 1024;
const EMPTY_STOP_TEXT = stopTextHash("");
const TERMINAL_REASONS = new Set(["end_turn", "stop_sequence", "max_tokens", "refusal"]);

export function preparePtyPrompt(prompt) {
  if (Array.isArray(prompt) && prompt.every((b) => b.type === "text")) prompt = prompt.map((b) => b.text).join("\n");
  if (typeof prompt !== "string")
    throw ptyError(
      "PTY_IMAGES_UNSUPPORTED",
      "Interactive Claude CLI does not support images. Use an SDK channel for this turn.",
    );
  const normalized = prompt.replaceAll("\x1b[201~", "").replaceAll("\r\n", "\n");
  if (
    !normalized.trim() ||
    /[\x00-\x08\x0b-\x1f\x7f-\x9f]/.test(normalized) ||
    Buffer.byteLength(normalized) > 128 * 1024
  ) {
    throw ptyError(
      "PTY_INVALID_PROMPT",
      "PTY prompt is blank, contains a terminal control character, or exceeds 128 KiB",
    );
  }
  if (/^\s*[/!#@]/u.test(normalized))
    throw ptyError(
      "PTY_RESERVED_PREFIX",
      "Interactive Claude CLI cannot safely submit a prompt starting with /, !, #, or @. Use an SDK channel for literal text.",
    );
  return normalized;
}

function inside(root, candidate) {
  const relative = path.relative(root, candidate);
  return relative && relative !== ".." && !relative.startsWith(".." + path.sep) && !path.isAbsolute(relative);
}

function checkTranscript(root, file, sid) {
  if (
    typeof file !== "string" ||
    !path.isAbsolute(file) ||
    path.basename(file).toLowerCase() !== sid.toLowerCase() + ".jsonl" ||
    !inside(root, file)
  ) {
    throw ptyError("PTY_TRANSCRIPT_UNSAFE", "CLI reported a transcript outside the isolated profile");
  }
  // New transcripts may not exist at SessionStart. Do not traverse links or junctions.
  for (let p = file; p === root || inside(root, p); p = path.dirname(p)) {
    if (fs.lstatSync(p, { throwIfNoEntry: false })?.isSymbolicLink())
      throw ptyError("PTY_TRANSCRIPT_UNSAFE", "CLI transcript paths must not be links");
  }
  return file;
}

function readTail(file, cursor) {
  const size = fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0;
  if (size < cursor.offset || size - cursor.base > MAX_LOG_BYTES)
    throw ptyError("PTY_LOG_LIMIT", "An interactive CLI log was reset or exceeded the turn byte limit");
  if (size === cursor.offset) return "";
  const fd = fs.openSync(file, "r");
  try {
    const buffer = Buffer.allocUnsafe(size - cursor.offset);
    const n = fs.readSync(fd, buffer, 0, buffer.length, cursor.offset);
    cursor.offset += n;
    return cursor.decoder.write(buffer.subarray(0, n));
  } finally {
    fs.closeSync(fd);
  }
}

const cursor = (base = 0) => ({ offset: base, base, decoder: new StringDecoder("utf8"), pending: "" });
function readRows(file, position) {
  const lines = (position.pending + readTail(file, position)).split("\n");
  position.pending = lines.pop();
  return lines
    .filter((l) => l.trim())
    .map((l) => {
      try {
        return JSON.parse(l);
      } catch {
        throw ptyError("PTY_LOG_INVALID", "Interactive CLI produced invalid JSONL");
      }
    });
}

export function terminalIssue(text, submitted) {
  const screen = text
    .replace(/\x1b\][^\x07]*(?:\x07|\x1b\\)/g, " ")
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, " ")
    .replace(/\s+/g, " ");
  if (!submitted && /trust this (?:folder|workspace)|is this a project you created|quick safety check/i.test(screen)) {
    return ptyError(
      "PTY_WORKSPACE_UNTRUSTED",
      "Claude CLI has not trusted this workspace. Open PowerShell in that directory, run " +
        INTERACTIVE_TRUST +
        ", and review and accept the trust dialog yourself.",
    );
  }
  if (
    !submitted &&
    /select login method|should i use this api key|not logged in|choose (?:the |a )?theme|choose the text style/i.test(
      screen,
    )
  ) {
    return ptyError(
      "PTY_LOGIN_REQUIRED",
      "Complete onboarding and login in the isolated profile from PowerShell: " + INTERACTIVE_LOGIN,
    );
  }
  if (!submitted && /no conversation found|invalid session id|cannot resume/i.test(screen)) {
    return ptyError(
      "PTY_RESUME_NOT_FOUND",
      "This conversation is not available in the selected Claude profile. Switch back or start a new Harness session.",
    );
  }
  // StatusLine / transcript are authoritative. Do not classify an echoed user prompt as an API error.
  return null;
}

function assistantFrame(row, sid) {
  if (row.type !== "assistant" || row.isSidechain || !row.message || row.message.role !== "assistant") return null;
  if (row.isApiErrorMessage || row.message.model === "<synthetic>" || row.error) {
    const kind = typeof row.error === "string" ? row.error : "";
    if (/rate_limit|usage_limit/.test(kind))
      throw ptyError("PTY_RATE_LIMIT", "Claude CLI recorded a quota or API rate-limit error");
    if (/auth/.test(kind))
      throw ptyError("PTY_LOGIN_REQUIRED", "Interactive Claude CLI login required: " + INTERACTIVE_LOGIN);
    throw ptyError("PTY_API_FAILED", "Claude CLI recorded an API error in the transcript");
  }
  const msg = row.message;
  if (!Array.isArray(msg.content) || typeof msg.id !== "string") return null;
  if (
    msg.content.some(
      (b) => b?.type === "server_tool_use" || (b?.type === "tool_use" && !String(b.name).startsWith("mcp__")),
    )
  )
    throw ptyError("PTY_UNEXPECTED_TOOL", "Interactive Claude CLI reported a non-Harness tool; turn terminated");
  const content = msg.content.filter((b) => ["text", "thinking", "redacted_thinking", "tool_use"].includes(b?.type));
  return content.length || (msg.content.length === 0 && TERMINAL_REASONS.has(msg.stop_reason))
    ? {
        type: "assistant",
        uuid: row.uuid,
        session_id: sid,
        message: {
          id: msg.id,
          role: "assistant",
          model: msg.model,
          content,
          stop_reason: msg.stop_reason,
          usage: msg.usage,
        },
      }
    : null;
}

function toolResultFrame(row, sid) {
  const content = row.message?.content;
  if (
    row.type !== "user" ||
    row.isSidechain ||
    !Array.isArray(content) ||
    !content.some((b) => b?.type === "tool_result")
  )
    return null;
  return { type: "user", uuid: row.uuid, session_id: sid, message: { role: "user", content } };
}

function combinedUsage(usageById) {
  if (![...usageById.values()].some(Boolean)) return undefined;
  const result = { input_tokens: 0, output_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
  const known = (n) => Number.isSafeInteger(n) && n >= 0;
  let thinkingTotal = 0;
  let thinkingKnown = true;
  for (const u of usageById.values()) {
    if (!u) {
      thinkingKnown = false;
      continue;
    }
    for (const key of ["input_tokens", "output_tokens", "cache_read_input_tokens"]) {
      if (known(u[key])) result[key] += u[key];
    }
    let cacheCreation = 0;
    for (const key of ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"]) {
      const count = u.cache_creation?.[key];
      if (!known(count)) continue;
      result.cache_creation ??= {};
      result.cache_creation[key] = (result.cache_creation[key] ?? 0) + count;
      cacheCreation += count;
    }
    result.cache_creation_input_tokens += known(u.cache_creation_input_tokens)
      ? u.cache_creation_input_tokens
      : cacheCreation;
    const thinking = u.output_tokens_details?.thinking_tokens;
    if (known(thinking)) thinkingTotal += thinking;
    else thinkingKnown = false;
  }
  if (thinkingKnown) result.output_tokens_details = { thinking_tokens: thinkingTotal };
  return result;
}

export function createInteractiveQuery({
  buildCliArgs,
  leanEnv,
  spawn = spawnHidden,
  env = process.env,
  python,
  bootMs = 20000,
  promptMs = 12000,
  turnMs = 29 * 60000,
  pollMs = 80,
  readyMs = 350,
  settleMs = 4450,
  killMs = 1400,
} = {}) {
  return ({ prompt, options }) => {
    const signal = options.abortController?.signal;
    const stop = new AbortController();
    let child,
      exited,
      interrupted = false,
      started = false,
      done;
    const closed = new Promise((resolve) => {
      done = resolve;
    });
    let quota;
    const end = () => stop.abort();
    const requestStop = () => {
      if (child?.stdin && !child.stdin.destroyed && !child.stdin.writableEnded)
        child.stdin.end(JSON.stringify({ type: "kill" }) + "\n");
    };
    const run = (async function* () {
      let tmp;
      started = true;
      signal?.addEventListener("abort", end, { once: true });
      stop.signal.addEventListener("abort", requestStop, { once: true });
      try {
        if (signal?.aborted || stop.signal.aborted) return;
        const text = preparePtyPrompt(prompt);
        if (
          options.resumeSessionAt ||
          options.resumeDropsTurn ||
          options.forkSession ||
          options.persistSession === false
        )
          throw ptyError(
            "PTY_REWIND_UNAVAILABLE",
            "Interactive Claude CLI does not support verified rewind, fork or ephemeral conversations.",
          );
        // 工具只经 Harness MCP 暴露，权限在服务端校验；内置工具由 --tools '' 关闭。
        // Tools come only from the Harness MCP servers, which enforce permissions server-side.
        if (options.hooks)
          throw ptyError(
            "PTY_HANDOFF_UNAVAILABLE",
            "Interactive Claude CLI does not support dynamic hooks or in-turn handoff.",
          );
        const cliEnv = interactiveEnv(leanEnv, env);
        const pythonBin = python ?? resolvePtyPython(cliEnv);
        if (!pythonBin)
          throw ptyError("PTY_PYTHON_MISSING", "Interactive Claude CLI requires a native python.exe on PATH");
        if (!options.pathToClaudeCodeExecutable)
          throw ptyError("PTY_CLI_MISSING", "Install the official Claude CLI before using the interactive channel");
        const sid = options.resume ?? randomUUID();
        if (!UUID.test(sid)) throw ptyError("PTY_INVALID_SESSION", "Invalid Claude session UUID");
        const projects = path.join(cliEnv.CLAUDE_CONFIG_DIR, "projects");
        // 服务端传 \\?\ 扩展路径，JS 版 realpathSync 会对它报 EISDIR / The server passes \\?\ paths, which only the native realpath accepts.
        const cwd = fs.realpathSync.native(options.cwd);
        const resumeFile = path.join(projects, cwd.replace(/[^a-zA-Z0-9]/g, "-"), sid + ".jsonl");
        if (options.resume) {
          checkTranscript(projects, resumeFile, sid);
          if (!fs.existsSync(resumeFile))
            throw ptyError("PTY_RESUME_NOT_FOUND", "找不到独立 CLI 配置中的旧会话。请切回原通道或新建 Harness 会话。");
        }
        // mcp.json 含会话令牌；目录名带上进程号，桥接崩溃后下次启动能认出并清掉 / mcp.json holds the session token; the pid lets the next start clean up after a crash.
        tmp = fs.mkdtempSync(path.join(os.tmpdir(), "harness-claude-pty-" + process.pid + "-"));
        const [events, screen, settings, mcp, system, expected] = [
          "events.jsonl",
          "screen",
          "settings.json",
          "mcp.json",
          "system.txt",
          "prompt.txt",
        ].map((n) => path.join(tmp, n));
        // Shell variables are expanded as one argument each, not reinterpreted as script text.
        const slash = (value) => value.split(String.fromCharCode(92)).join("/");
        Object.assign(cliEnv, {
          HARNESS_PTY_EVENTS: events,
          HARNESS_PTY_EXPECTED: expected,
          HARNESS_PTY_NODE: slash(process.execPath),
          HARNESS_PTY_HOOK: slash(HOOK),
        });
        const command = (name) => '"$HARNESS_PTY_NODE" "$HARNESS_PTY_HOOK" ' + name;
        const hook = (name) => [{ hooks: [{ type: "command", command: command(name), timeout: 3 }] }];
        fs.writeFileSync(
          settings,
          JSON.stringify({
            hooks: {
              SessionStart: hook("start"),
              UserPromptSubmit: hook("prompt"),
              Stop: hook("stop"),
              StopFailure: hook("failure"),
            },
            statusLine: { type: "command", command: command("status") },
          }),
          { mode: 0o600 },
        );
        fs.writeFileSync(mcp, JSON.stringify({ mcpServers: options.mcpServers ?? {} }), { mode: 0o600 });
        fs.writeFileSync(expected, text, { mode: 0o600 });
        if (typeof options.systemPrompt === "string" && options.systemPrompt)
          fs.writeFileSync(system, options.systemPrompt, { mode: 0o600 });
        const args = buildCliArgs({
          interactive: true,
          model: options.model,
          effort: options.effort,
          maxThinkingTokens: options.maxThinkingTokens,
          resume: options.resume,
          mcpConfigPath: mcp,
          allowedTools: options.allowedTools,
        });
        args.push("--settings", settings, "--system-prompt-snapshot", "off");
        if (!options.resume) args.push("--session-id", sid);
        if (fs.existsSync(system)) args.push("--system-prompt-file", system);
        if (stop.signal.aborted) return;
        child = spawn(
          pythonBin,
          ["-I", HOST, "--cwd", cwd, "--screen", screen, "--", options.pathToClaudeCodeExecutable, ...args],
          { env: cliEnv, cwd: tmp, shell: false, stdio: ["pipe", "pipe", "pipe"] },
        );
        let live = true,
          failure = null,
          ack = false,
          stdout = "";
        exited = new Promise((resolve) => {
          child.once("close", (code) => {
            live = false;
            resolve(code);
          });
          child.once("error", () => {
            failure = ptyError("PTY_SPAWN_FAILED", "Unable to start the interactive Claude PTY");
          });
        });
        child.stderr?.resume();
        child.stdin.on("error", () => {
          if (!stop.signal.aborted) failure = ptyError("PTY_INPUT_FAILED", "ConPTY input disconnected");
        });
        child.stdout.on("data", (b) => {
          stdout += b.toString();
          if (stdout.length > 16384) {
            failure = ptyError("PTY_PROTOCOL_ERROR", "PTY control message is too large");
            return;
          }
          const lines = stdout.split("\n");
          stdout = lines.pop();
          for (const line of lines.filter(Boolean)) {
            try {
              const message = JSON.parse(line);
              if (message.event === "started") ack = true;
              if (message.event === "not_started")
                failure = ptyError("PTY_SPAWN_FAILED", "The PTY host could not start the official Claude executable");
              if (message.event === "exit" && !stop.signal.aborted)
                failure = ptyError("PTY_CLI_EXIT", "Claude CLI exited before a verified end of turn");
            } catch {
              failure = ptyError("PTY_PROTOCOL_ERROR", "Unrecognized PTY control frame");
            }
          }
        });
        const hookPos = cursor(),
          screenPos = cursor(),
          usage = new Map();
        const bootUntil = Date.now() + bootMs;
        let ready,
          readyAt,
          confirmed,
          submittedAt,
          stopped,
          screenTail = "",
          transcript,
          transcriptPos,
          lastAssistant,
          finalText = "",
          activeAt,
          awaitingReply = false;
        const openTools = new Set();
        while (!stop.signal.aborted) {
          if (failure || !live)
            throw failure ?? ptyError("PTY_CLI_EXIT", "Claude CLI exited before a verified end of turn");
          const screenChunk = readTail(screen, screenPos);
          if (!submittedAt) {
            screenTail = (screenTail + screenChunk).slice(-48000);
            const issue = terminalIssue(screenTail, false);
            if (issue) {
              if (issue.code === "PTY_WORKSPACE_UNTRUSTED") issue.message += " 需要信任的目录 / Directory: " + cwd;
              throw issue;
            }
          }
          for (const row of readRows(events, hookPos)) {
            if (row?.session_id !== sid) continue;
            if (row.event === "start" && !ready) {
              ready = row;
              readyAt = Date.now();
            }
            if (!submittedAt) continue;
            activeAt = Date.now();
            if (row.event === "prompt") {
              if (row.matches !== true || confirmed || typeof row.prompt_id !== "string" || !row.prompt_id)
                throw ptyError("PTY_PROMPT_MISMATCH", "Claude CLI did not receive the expected prompt exactly once");
              confirmed = row.prompt_id;
            }
            if (confirmed && row.prompt_id === confirmed) {
              if (row.event === "failure")
                throw ptyError(
                  /rate_limit/.test(row.kind) ? "PTY_RATE_LIMIT" : "PTY_API_FAILED",
                  "Claude CLI StopFailure: " + row.kind,
                );
              if (row.event === "stop") stopped ??= { at: Date.now(), textHash: row.text_hash };
              if (row.event === "status" && Object.keys(row.usage?.rate_limits ?? {}).length) quota = row.usage;
            }
          }
          if (!submittedAt && ready && ack && Date.now() - readyAt >= readyMs) {
            transcript = checkTranscript(projects, ready.transcript_path, sid);
            if (options.resume && path.relative(resumeFile, transcript))
              throw ptyError("PTY_RESUME_NOT_FOUND", "The CLI did not open the requested transcript");
            transcriptPos = cursor(fs.statSync(transcript, { throwIfNoEntry: false })?.size ?? 0);
            if (stop.signal.aborted) break;
            submittedAt = Date.now();
            child.stdin.write(JSON.stringify({ type: "input", text, paste: true }) + "\n");
          }
          if (confirmed) {
            checkTranscript(projects, transcript, sid);
            for (const row of readRows(transcript, transcriptPos)) {
              if (!row || (row.sessionId && row.sessionId !== sid)) continue;
              activeAt = Date.now();
              const toolResult = toolResultFrame(row, sid);
              if (toolResult) {
                for (const b of toolResult.message.content)
                  if (b.type === "tool_result") openTools.delete(b.tool_use_id);
                finalText = "";
                awaitingReply = true;
                yield toolResult;
                if (stop.signal.aborted) break;
                continue;
              }
              const frame = assistantFrame(row, sid);
              if (!frame) continue;
              const first = !lastAssistant;
              const { id, content, stop_reason } = frame.message;
              const blockText = content
                .filter((b) => b.type === "text")
                .map((b) => b.text)
                .join("");
              const sameReply = !awaitingReply && lastAssistant?.id === id;
              const toolUse = content.some((b) => b.type === "tool_use");
              lastAssistant = {
                id,
                stopReason: stop_reason ?? (sameReply ? lastAssistant.stopReason : undefined),
                text: (sameReply ? lastAssistant.text : "") + blockText,
                toolUse: toolUse || (sameReply && lastAssistant.toolUse),
              };
              awaitingReply = false;
              for (const b of content) if (b.type === "tool_use") openTools.add(b.id);
              if (first) yield { type: "system", subtype: "init", session_id: sid, model: ready.model };
              if (stop.signal.aborted) break;
              const previousUsage = usage.get(id);
              const currentUsage = frame.message.usage;
              if (previousUsage && currentUsage) {
                usage.set(id, {
                  ...previousUsage,
                  ...currentUsage,
                  cache_creation: { ...previousUsage.cache_creation, ...currentUsage.cache_creation },
                  output_tokens_details: {
                    ...previousUsage.output_tokens_details,
                    ...currentUsage.output_tokens_details,
                  },
                });
              } else if (!previousUsage) usage.set(id, currentUsage);
              finalText += blockText;
              yield frame;
              if (stop.signal.aborted) break;
            }
          }
          if (stop.signal.aborted) break;
          // Stop can precede the transcript flush. Match its final text against complete JSONL
          // records, or use an explicit terminal marker when the hook didn't provide text.
          if (stopped && lastAssistant && !openTools.size && !transcriptPos.pending) {
            const { text, stopReason, toolUse } = lastAssistant;
            const terminal = TERMINAL_REASONS.has(stopReason);
            const complete =
              stopped.textHash && stopped.textHash !== EMPTY_STOP_TEXT
                ? !awaitingReply && stopTextHash(text) === stopped.textHash
                : (terminal && !awaitingReply && (stopped.textHash === undefined || !text)) ||
                  (toolUse && awaitingReply && (stopped.textHash === EMPTY_STOP_TEXT || stopReason === "tool_use"));
            if (complete) {
              yield {
                type: "result",
                subtype: "success",
                is_error: false,
                session_id: sid,
                result: finalText,
                usage: combinedUsage(usage),
              };
              return;
            }
          }
          const now = Date.now();
          if (!submittedAt && now >= bootUntil)
            throw ptyError(
              "PTY_START_TIMEOUT",
              "Claude CLI did not reach a trusted, authenticated prompt before the startup watchdog",
            );
          if (submittedAt && !confirmed && now - submittedAt >= promptMs)
            throw ptyError("PTY_PROMPT_TIMEOUT", "Claude CLI did not confirm the submitted prompt");
          if (stopped && now - stopped.at >= settleMs)
            throw ptyError("PTY_TRANSCRIPT_INCOMPLETE", "Claude CLI stopped without a complete assistant transcript");
          // 工具执行期间没有新记录，不算静默 / A running tool writes nothing, so its time is not silence.
          if (!stopped && submittedAt && !openTools.size && now - (activeAt ?? submittedAt) >= turnMs)
            throw ptyError("PTY_TURN_TIMEOUT", "Claude CLI did not report a completed turn before the watchdog");
          try {
            await delay(pollMs, undefined, { signal: stop.signal });
          } catch (e) {
            if (!stop.signal.aborted) throw e;
          }
        }
        if (!interrupted && !signal?.aborted)
          throw ptyError("PTY_QUERY_CLOSED", "The interactive query was closed before completion");
      } finally {
        signal?.removeEventListener("abort", end);
        stop.signal.removeEventListener("abort", requestStop);
        requestStop();
        if (exited && !(await Promise.race([exited.then(() => true), delay(killMs, false, { ref: false })]))) {
          child.kill(); // Closing the ConPTY host's Windows Job also kills descendants.
          if (!(await Promise.race([exited.then(() => true), delay(killMs, false, { ref: false })]))) {
            const error = ptyError("PTY_EXIT_UNCONFIRMED", "Could not confirm termination of the Claude PTY host");
            done(error);
            // biome-ignore lint/correctness/noUnsafeFinally: a child that may still run outranks the original error
            throw error;
          }
        }
        if (tmp) {
          try {
            fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 2, retryDelay: 50 });
          } catch {
            /* best effort */
          }
        }
        done();
      }
    })();
    return {
      [Symbol.asyncIterator]: () => run,
      close: () => {
        end();
        if (!started) done();
        return closed.then((error) => {
          if (error) throw error;
        });
      },
      interrupt: () => {
        interrupted = true;
        end();
        return closed.then((error) => {
          if (error) throw error;
          return { mode: "process_terminated" };
        });
      },
      usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET: async () => quota,
    };
  };
}
