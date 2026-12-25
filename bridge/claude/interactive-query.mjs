// The interactive Claude CLI as a query like that of the SDK: it runs in a terminal that nobody sees and gets its prompt
// as a paste. Its answer comes from the files that it writes.

import { randomUUID } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnHidden } from "./child-process.mjs";
import { interactiveEnv, ptyError, resolvePtyPython } from "./interactive-env.mjs";
import { checkTranscript } from "./interactive-transcript.mjs";
import { InteractiveTurn } from "./interactive-turn.mjs";
import { LEAN_SDK_BASELINE } from "./launch-options.mjs";
import { PtyHost } from "./pty-host.mjs";

const HOST = fileURLToPath(new URL("./pty-host.py", import.meta.url));
const HOOK = fileURLToPath(new URL("./interactive-hook.mjs", import.meta.url));
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const LIMITS = {
  bootMs: 20_000,
  promptMs: 12_000,
  turnMs: 29 * 60_000,
  pollMs: 80,
  readyMs: 350,
  settleMs: 4450,
  killMs: 1400,
};

// Shell variables are expanded as one argument each, not reinterpreted as script text.
const command = (name) => `"$HARNESS_PTY_NODE" "$HARNESS_PTY_HOOK" ${name}`;
const hook = (name) => [{ hooks: [{ type: "command", command: command(name), timeout: 3 }] }];
const SETTINGS = {
  ...LEAN_SDK_BASELINE.settings,
  hooks: {
    SessionStart: hook("start"),
    UserPromptSubmit: hook("prompt"),
    Stop: hook("stop"),
    StopFailure: hook("failure"),
    Notification: hook("notice"),
  },
  statusLine: { type: "command", command: command("status") },
};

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

/** Checks what the turn needs, and says where and for which session the CLI runs. */
function planLaunch(options, { leanEnv, env, python }) {
  if (options.resumeSessionAt || options.forkSession || options.persistSession === false)
    throw ptyError(
      "PTY_REWIND_UNAVAILABLE",
      "Interactive Claude CLI does not support verified rewind, fork or ephemeral conversations.",
    );
  // The built-in tools are off (--tools ''). Tools come only from the Harness MCP servers, which enforce permissions.
  if (options.hooks)
    throw ptyError(
      "PTY_HANDOFF_UNAVAILABLE",
      "Interactive Claude CLI does not support dynamic hooks or in-turn handoff.",
    );
  const cliEnv = interactiveEnv(leanEnv, env);
  const pythonBin = python ?? resolvePtyPython(cliEnv);
  if (!pythonBin) throw ptyError("PTY_PYTHON_MISSING", "Interactive Claude CLI requires a native python.exe on PATH");
  if (!options.pathToClaudeCodeExecutable)
    throw ptyError("PTY_CLI_MISSING", "Install the official Claude CLI before using the interactive channel");
  const sid = options.resume ?? randomUUID();
  if (!UUID.test(sid)) throw ptyError("PTY_INVALID_SESSION", "Invalid Claude session UUID");
  const projects = path.join(cliEnv.CLAUDE_CONFIG_DIR, "projects");
  // The server passes \\?\ paths, which only the native realpath accepts.
  const cwd = fs.realpathSync.native(options.cwd);
  const plan = { cliEnv, pythonBin, sid, projects, cwd };
  if (options.resume) {
    plan.resumeFile = path.join(projects, cwd.replace(/[^a-zA-Z0-9]/g, "-"), sid + ".jsonl");
    checkTranscript(projects, plan.resumeFile, sid);
    if (!fs.existsSync(plan.resumeFile))
      throw ptyError(
        "PTY_RESUME_NOT_FOUND",
        "The separate configuration of the CLI does not have this session. Switch back to the channel it began on, or start a new session.",
      );
  }
  return plan;
}

/** Writes what the CLI and its hooks read. Returns the paths, also of the files that they write. */
function writeLaunchFiles(dir, text, { mcpServers = {}, systemPrompt }) {
  const write = (name, content) => {
    const file = path.join(dir, name);
    fs.writeFileSync(file, content, { mode: 0o600 });
    return file;
  };
  return {
    dir,
    events: path.join(dir, "events.jsonl"),
    screen: path.join(dir, "screen"),
    settings: write("settings.json", JSON.stringify(SETTINGS)),
    mcp: write("mcp.json", JSON.stringify({ mcpServers })),
    expected: write("prompt.txt", text),
    system: typeof systemPrompt === "string" && systemPrompt ? write("system.txt", systemPrompt) : undefined,
  };
}

/** One turn. Like a query of the SDK, it does nothing before someone reads its messages. */
class InteractiveQuery {
  #prompt;
  #options;
  #config;
  #stop = new AbortController();
  #started = false;
  #interrupted = false;
  #turn;
  /** Resolves when nothing of the turn is left, or with the error that a process may still run. */
  #ended = Promise.withResolvers();
  #messages;

  constructor(prompt, options, config) {
    this.#prompt = prompt;
    this.#options = options;
    this.#config = config;
    this.#messages = this.#run();
  }

  async *#run() {
    this.#started = true;
    const signal = this.#options.abortController?.signal;
    const stop = this.#stop.signal;
    const end = () => this.#stop.abort();
    signal?.addEventListener("abort", end, { once: true });
    let dir;
    let host;
    try {
      if (signal?.aborted || stop.aborted) return;
      const text = preparePtyPrompt(this.#prompt);
      const plan = planLaunch(this.#options, this.#config);
      // mcp.json holds the session token; the pid lets the next start clean up after a crash.
      dir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-claude-pty-" + process.pid + "-"));
      const files = writeLaunchFiles(dir, text, this.#options);
      host = new PtyHost(this.#spawn(plan, files), stop);
      this.#turn = new InteractiveTurn(host, text, plan, files, this.#config.limits);
      const complete = yield* this.#turn.messages(stop);
      if (!complete && !this.#interrupted && !signal?.aborted)
        throw ptyError("PTY_QUERY_CLOSED", "The interactive query was closed before completion");
    } finally {
      signal?.removeEventListener("abort", end);
      await this.#cleanUp(host, dir); // Its error, a process that may still run, outranks that of the turn.
    }
  }

  #spawn({ cliEnv, pythonBin, sid, cwd }, files) {
    const { pathToClaudeCodeExecutable, model, effort, maxThinkingTokens, resume, allowedTools } = this.#options;
    const args = this.#config.buildCliArgs({
      interactive: true,
      model,
      effort,
      maxThinkingTokens,
      resume,
      mcpConfigPath: files.mcp,
      allowedTools,
    });
    args.push("--settings", files.settings, "--system-prompt-snapshot", "off");
    if (!resume) args.push("--session-id", sid);
    if (files.system) args.push("--system-prompt-file", files.system);
    const env = {
      ...cliEnv,
      HARNESS_PTY_EVENTS: files.events,
      HARNESS_PTY_EXPECTED: files.expected,
      HARNESS_PTY_NODE: process.execPath.replaceAll("\\", "/"),
      HARNESS_PTY_HOOK: HOOK.replaceAll("\\", "/"),
    };
    return this.#config.spawn(
      pythonBin,
      ["-I", HOST, "--cwd", cwd, "--screen", files.screen, "--", pathToClaudeCodeExecutable, ...args],
      { env, cwd: files.dir, shell: false, stdio: ["pipe", "pipe", "pipe"] },
    );
  }

  async #cleanUp(host, dir) {
    try {
      await host?.end(this.#config.limits.killMs);
    } catch (error) {
      this.#ended.resolve(error);
      throw error;
    }
    try {
      if (dir) fs.rmSync(dir, { recursive: true, force: true, maxRetries: 2, retryDelay: 50 });
    } catch {
      // The next start of the bridge deletes it.
    }
    this.#ended.resolve();
  }

  [Symbol.asyncIterator]() {
    return this.#messages;
  }

  async close() {
    this.#stop.abort();
    if (!this.#started) this.#ended.resolve();
    const error = await this.#ended.promise;
    if (error) throw error;
  }

  async interrupt() {
    this.#interrupted = true;
    await this.close();
    return { mode: "process_terminated" };
  }

  async usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET() {
    return this.#turn?.quota;
  }
}

/** Returns a function like `query` of the SDK. The limits are for tests. */
export function createInteractiveQuery({
  buildCliArgs,
  leanEnv,
  spawn = spawnHidden,
  env = process.env,
  python,
  ...limits
} = {}) {
  const config = { buildCliArgs, leanEnv, spawn, env, python, limits: { ...LIMITS, ...limits } };
  return ({ prompt, options }) => new InteractiveQuery(prompt, options, config);
}
