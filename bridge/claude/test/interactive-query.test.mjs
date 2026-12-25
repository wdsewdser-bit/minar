import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PassThrough, Writable } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS } from "../../test/child.mjs";
import { INTERACTIVE } from "../channel.mjs";
import { samePtyPrompt, statusQuota, stopTextHash } from "../interactive-hook.mjs";
import { createInteractiveQuery, preparePtyPrompt } from "../interactive-query.mjs";
import { buildCliArgs, LEAN_ENV } from "../launch-options.mjs";
import { supportedModels } from "../models.mjs";
import { checkInteractiveCli, runSelfCheck } from "../selfcheck.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

/** What the terminal shows when the CLI asks something instead of starting. */
const SCREENS = {
  trust: "Quick safety check: Is this a project you created or one you trust?",
  login: "\x1b[1mSelect login method:\x1b[0m",
};
/** What the PTY host says when something is wrong with it. */
const HOST_FAILURES = {
  "not-started": '{"event":"not_started"}\n',
  garbage: "Traceback (most recent call last):\n",
};

const transcriptOf = ({ cfg, cwd }, sid) =>
  path.join(cfg, "projects", cwd.replace(/[^a-zA-Z0-9]/g, "-"), sid + ".jsonl");

/** The files that the CLI and its hooks write to. */
function cliFiles(args, env, dirs) {
  const value = (name) => args[args.indexOf(name) + 1];
  const sid = value(args.includes("--resume") ? "--resume" : "--session-id");
  const transcript = transcriptOf(dirs, sid);
  fs.mkdirSync(path.dirname(transcript), { recursive: true });
  return {
    value,
    sid,
    transcript,
    event: (event, extra = {}) =>
      fs.appendFileSync(
        env.HARNESS_PTY_EVENTS,
        JSON.stringify({ event, session_id: sid, prompt_id: "p1", ...extra }) + "\n",
      ),
    append: (...rows) => fs.appendFileSync(transcript, rows.map((row) => JSON.stringify(row) + "\n").join("")),
  };
}

/** The start of the CLI: it names its transcript, unless it has a question. */
function start(scenario, { value, sid, transcript, event }, { cfg }) {
  if (scenario === "startup-timeout") return;
  if (SCREENS[scenario]) return fs.writeFileSync(value("--screen"), SCREENS[scenario]);
  event("start", { session_id: "another", transcript_path: "elsewhere" });
  let transcript_path = transcript;
  if (scenario === "outside") transcript_path = path.join(cfg, sid + ".jsonl");
  if (scenario === "other-project") transcript_path = path.join(cfg, "projects", "other", sid + ".jsonl");
  if (scenario === "link") {
    fs.rmdirSync(path.dirname(transcript));
    fs.symlinkSync(cfg, path.dirname(transcript), "junction");
  }
  event("start", { transcript_path, model: "claude-haiku-5-5" });
}

/** The answer of the CLI to the prompt. */
function answer(scenario, { value, sid, transcript, event, append }) {
  event("prompt", { matches: scenario !== "mismatch" });
  if (scenario === "twice") return event("prompt", { matches: true });
  if (scenario === "error") return event("failure", { kind: "overloaded" });
  if (scenario === "rate") return event("failure", { kind: "rate_limit" });
  if (scenario === "interrupt") return;
  if (scenario === "question") return event("notice", { asks: true, refused: false });
  if (scenario === "refused-empty") return event("notice", { asks: true, refused: true });
  const usage = {
    input_tokens: 42,
    output_tokens: 4,
    cache_read_input_tokens: 17,
    cache_creation_input_tokens: 160,
    cache_creation: { ephemeral_5m_input_tokens: 30, ephemeral_1h_input_tokens: 130 },
  };
  const noThinking = { ...usage, output_tokens_details: { thinking_tokens: 0 } };
  const row = (uuid, content, extra = {}) => ({
    type: "assistant",
    uuid,
    sessionId: sid,
    message: { role: "assistant", id: "request-1", model: "claude-haiku-5-5", content, usage, ...extra },
  });
  const text = (value, extra) => row("text", [{ type: "text", text: value }], extra);
  const tool = (name) =>
    row(
      "tool",
      [
        { type: "text", text: "I look. " },
        { type: "tool_use", id: "tool", name },
      ],
      { usage: noThinking },
    );
  const toolResult = {
    type: "user",
    uuid: "result",
    sessionId: sid,
    message: { role: "user", content: [{ type: "tool_result", tool_use_id: "tool", content: "ran" }] },
  };
  const useTool = (extra) => {
    append(tool("mcp__harness__run_code"));
    setTimeout(() => append(toolResult, text("DONE", { id: "request-2", ...extra })), 15);
    return "DONE";
  };
  const apiError = (error) => {
    append({ ...text("API error"), isApiErrorMessage: true, error });
    return "";
  };
  // Each one writes to the transcript and returns the last text, which the Stop hook reports.
  const transcripts = {
    late() {
      const line = JSON.stringify(text("OK"));
      fs.appendFileSync(transcript, line.slice(0, -4));
      setTimeout(() => fs.appendFileSync(transcript, line.slice(-4) + "\n"), 700);
      return "OK";
    },
    "slow-tool"() {
      append(tool("mcp__harness__run_code"));
      setTimeout(() => {
        append(toolResult, text("DONE", { id: "request-2" }));
        event("stop", { text_hash: stopTextHash("DONE") });
      }, 400);
    },
    refused() {
      // The CLI asks once more by itself. Then it waits in a menu, and no Stop hook runs.
      const refusal = { stop_reason: "refusal", stop_details: { type: "refusal", category: "cyber" } };
      const again = { type: "user", sessionId: sid, isMeta: true, message: { role: "user", content: "Go on" } };
      append(text("Half", refusal), again, text("Half again", { id: "request-2", ...refusal }));
      event("notice", { asks: true, refused: true });
    },
    "empty-terminal"() {
      append(row("end", [], { stop_reason: "end_turn" }));
      return "";
    },
    missing: () => "OK",
    "legacy-incomplete": () => undefined,
    "wrong-text"() {
      append(text("other", { stop_reason: "end_turn" }));
      return "OK";
    },
    tool() {
      append(tool("Bash"));
      return "OK";
    },
    "tool-only"() {
      append(tool("mcp__harness__run_code"), toolResult);
      return "";
    },
    mcp: useTool,
    "mixed-thinking": useTool,
    "missing-usage": () => useTool({ usage: undefined }),
    "known-zero"() {
      append(text("", { usage: noThinking }), text("OK")); // The last row of the answer does not repeat it.
      return "OK";
    },
    "row-rate": () => apiError("rate_limit"),
    "row-login": () => apiError("authentication_failed"),
    ok() {
      // None of this is about the turn.
      fs.writeFileSync(value("--screen"), SCREENS.login);
      event("failure", { prompt_id: "p0", kind: "overloaded" });
      append({ ...text("of a subagent"), isSidechain: true }, { ...text("elsewhere"), sessionId: "another" });
      append(text("OK"));
      return "OK";
    },
  };
  append(row("thinking", [{ type: "thinking", thinking: "brief" }]));
  const expected = (transcripts[scenario] ?? transcripts.ok)();
  if (scenario === "slow-tool" || scenario === "refused") return;
  if (scenario !== "no-quota")
    event("status", { usage: statusQuota({ five_hour: { used_percentage: 12, resets_at: 1_800_000_000 } }) });
  event("stop", expected === undefined ? {} : { text_hash: stopTextHash(expected) });
}

/** A PTY host with a CLI that follows the scenario. */
function fakeHost(scenario, files, { inputs, prompted, dirs }) {
  const host = new EventEmitter();
  host.stdout = new PassThrough();
  host.stderr = new PassThrough();
  const end = () => {
    if (scenario !== "stuck") queueMicrotask(() => host.emit("close", 0));
  };
  host.kill = () => {
    host.killed = true;
    end();
  };
  host.stdin = new Writable({
    write(chunk, _, done) {
      for (const input of String(chunk).trim().split("\n").map(JSON.parse)) {
        inputs.push(input);
        if (input.type === "kill") end();
        else {
          if (scenario === "crash") {
            host.stdout.write('{"event":"exit","code":1}\n');
            end();
          } else if (scenario !== "input-timeout") answer(scenario, files);
          prompted.resolve();
        }
      }
      done();
    },
  });
  queueMicrotask(() => {
    host.stdout.write(HOST_FAILURES[scenario] ?? '{"event":"started","pid":123}\n');
    start(scenario, files, dirs);
  });
  return host;
}

/** The folder with the files that one start of the CLI got. */
const launchFolder = ({ args }) => path.dirname(args[args.indexOf("--mcp-config") + 1]);

function fixture(t, scenario, options = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "claude-pty-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 70 }));
  const dirs = { cwd: fs.realpathSync(root), cfg: path.join(root, ".harness", "claude-cli") };
  const env = {
    USERPROFILE: root,
    PATH: "fake",
    CLAUDE_CODE_ENTRYPOINT: "sdk-probe",
    Claude_Config_Dir: "bad",
    ANTHROPIC_API_KEY: "synthetic",
    MCP_OLD: "synthetic",
  };
  const calls = [];
  const inputs = [];
  const prompted = Promise.withResolvers();
  const query = createInteractiveQuery({
    buildCliArgs,
    leanEnv: LEAN_ENV,
    env,
    python: "fake-python",
    spawn(bin, args, { env }) {
      const files = cliFiles(args, env, dirs);
      const json = (name) => JSON.parse(fs.readFileSync(files.value(name), "utf8"));
      const host = fakeHost(scenario, files, { inputs, prompted, dirs });
      calls.push({ bin, args, env, host, settings: json("--settings"), mcp: json("--mcp-config") });
      return host;
    },
    // Only the test of a limit makes that limit short.
    bootMs: 60_000,
    promptMs: 60_000,
    turnMs: 60_000,
    settleMs: 60_000,
    killMs: 60_000,
    pollMs: 5,
    readyMs: 0,
    ...options,
  });
  return {
    ...dirs,
    calls,
    inputs,
    /** Settled once the CLI has the prompt. */
    prompted: prompted.promise,
    query,
    options: {
      cwd: dirs.cwd,
      pathToClaudeCodeExecutable: "fake-claude.exe",
      model: "claude-haiku-5-5",
      effort: "low",
      systemPrompt: "Reply with OK.",
    },
  };
}

const collect = async (q) => {
  const frames = [];
  for await (const x of q) frames.push(x);
  return frames;
};

test("normalizes bracketed-paste escape and only accepts an exact or known wrapped prompt", () => {
  const text = "中文🙂\n" + "汉字".repeat(3000);
  assert.equal(preparePtyPrompt(text + "\x1b[201~"), text);
  assert.equal(
    samePtyPrompt(text, '\n\n<pasted_content id="abc1">\n' + text + '\n</pasted_content id="abc1">\n'),
    true,
  );
  assert.equal(
    samePtyPrompt(text, '\n\n<pasted_content id="abc1">\n' + text + 'X\n</pasted_content id="abc1">\n'),
    false,
  );
  for (const prefix of ["/", "!", "#", "@"])
    assert.throws(() => preparePtyPrompt("  " + prefix + " literal"), { code: "PTY_RESERVED_PREFIX" });
  assert.throws(() => preparePtyPrompt("embedded\x1b[A"), { code: "PTY_INVALID_PROMPT" });
  assert.throws(() => preparePtyPrompt([{ type: "image" }]), { code: "PTY_IMAGES_UNSUPPORTED" });
});

test("spawns only interactive CLI, derives SDK-shaped frames and quota, then closes host", async (t) => {
  const f = fixture(t, "ok");
  const query = f.query({ prompt: "hello", options: f.options });
  const frames = await collect(query);
  assert.deepEqual(
    frames.map((x) => x.type),
    ["system", "assistant", "assistant", "result"],
  );
  assert.equal(frames.at(-1).usage.input_tokens, 42);
  assert.equal(frames.at(-1).usage.cache_creation_input_tokens, 160);
  assert.deepEqual(frames.at(-1).usage.cache_creation, {
    ephemeral_5m_input_tokens: 30,
    ephemeral_1h_input_tokens: 130,
  });
  assert.equal(frames.at(-1).usage.output_tokens_details, undefined);
  assert.equal(frames.at(-1).result, "OK");
  assert.equal(
    (await query.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET()).rate_limits.five_hour.utilization,
    12,
  );
  assert.deepEqual(f.inputs, [{ type: "input", text: "hello", paste: true }, { type: "kill" }]);
  const { args, env, mcp } = f.calls[0];
  // The startup sweep finds a crashed bridge's token directory by this pid.
  const launchFiles = launchFolder(f.calls[0]);
  assert.match(path.basename(launchFiles), new RegExp("^harness-claude-pty-" + process.pid + "-"));
  assert.equal(fs.existsSync(launchFiles), false);
  for (const key of ["-p", "--input-format", "--output-format"]) assert.ok(!args.includes(key), key);
  assert.equal(args[args.indexOf("--tools") + 1], "");
  assert.equal(args[args.indexOf("--allowedTools") + 1], "mcp__harness__*");
  assert.equal(args[args.indexOf("--setting-sources") + 1], "");
  assert.equal(args[args.indexOf("--permission-mode") + 1], "dontAsk");
  assert.deepEqual(mcp, { mcpServers: {} });
  assert.equal(env.CLAUDE_CONFIG_DIR, f.cfg);
  for (const key of ["CLAUDE_CODE_ENTRYPOINT", "Claude_Config_Dir", "ANTHROPIC_API_KEY", "MCP_OLD"])
    assert.ok(!(key in env), key);
});

test("Stop waits for its final record, including a partially written JSONL line", async (t) => {
  const f = fixture(t, "late");
  const frames = await collect(f.query({ prompt: "hello", options: f.options }));
  assert.equal(frames.at(-1).result, "OK");
});

for (const scenario of ["missing", "wrong-text", "legacy-incomplete"]) {
  test("Stop without the matching transcript record fails: " + scenario, async (t) => {
    const f = fixture(t, scenario, { settleMs: 20 });
    const frames = [];
    await assert.rejects(
      async () => {
        for await (const frame of f.query({ prompt: "hello", options: f.options })) frames.push(frame);
      },
      { code: "PTY_TRANSCRIPT_INCOMPLETE" },
    );
    assert.ok(!frames.some((x) => x.type === "result"));
    assert.equal(f.inputs.at(-1).type, "kill");
  });
}

test("an immediate complete record does not wait for the transcript deadline or quota", {
  timeout: HANG_MS,
}, async (t) => {
  const f = fixture(t, "no-quota");
  const frames = await collect(f.query({ prompt: "hello", options: f.options }));
  assert.equal(frames.at(-1).result, "OK");
});

test("Stop hook publishes a digest rather than the raw final text", (t) => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "claude-stop-hook-"));
  t.after(() => fs.rmSync(temp, { recursive: true, force: true }));
  const events = path.join(temp, "events.jsonl");
  const child = spawnSync(
    process.execPath,
    [fileURLToPath(new URL("../interactive-hook.mjs", import.meta.url)), "stop"],
    {
      env: { HARNESS_PTY_EVENTS: events },
      input: JSON.stringify({ session_id: "sid", prompt_id: "p", last_assistant_message: "最终🙂" }),
    },
  );
  assert.equal(child.status, 0);
  assert.deepEqual(JSON.parse(fs.readFileSync(events, "utf8")), {
    event: "stop",
    session_id: "sid",
    prompt_id: "p",
    text_hash: stopTextHash("最终🙂"),
  });
});

test("the hook of a notice says whether the CLI asks something, and nothing else of it", (t) => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "claude-notice-hook-"));
  t.after(() => fs.rmSync(temp, { recursive: true, force: true }));
  const events = path.join(temp, "events.jsonl");
  const notice = { session_id: "sid", prompt_id: "p", cwd: "private" };
  for (const input of [
    { ...notice, notification_type: "permission_prompt", message: "Session paused" },
    { ...notice, notification_type: "permission_prompt", message: "Claude needs your permission" },
    { ...notice, notification_type: "idle_prompt", message: "Claude is waiting for your input" },
  ]) {
    const hook = fileURLToPath(new URL("../interactive-hook.mjs", import.meta.url));
    const child = spawnSync(process.execPath, [hook, "notice"], {
      env: { HARNESS_PTY_EVENTS: events },
      input: JSON.stringify(input),
    });
    assert.equal(child.status, 0);
  }
  const published = fs.readFileSync(events, "utf8").trim().split("\n").map(JSON.parse);
  const row = { event: "notice", session_id: "sid", prompt_id: "p" };
  assert.deepEqual(published, [
    { ...row, asks: true, refused: true },
    { ...row, asks: true, refused: false },
    { ...row, asks: false, refused: false },
  ]);
});

for (const [scenario, said] of [
  ["refused", "API Error: the safeguards flagged this message. Details: [cyber]"],
  ["refused-empty", "API Error: the safeguards flagged this message."],
]) {
  test("the menu after an answer that the safeguards stopped ends the turn: " + scenario, {
    timeout: HANG_MS,
  }, async (t) => {
    const f = fixture(t, scenario);
    const end = (await collect(f.query({ prompt: "hello", options: f.options }))).at(-1);
    // The host knows a block by these words, and tries again with the same model.
    assert.deepEqual([end.type, end.is_error, end.result], ["result", true, said]);
    assert.equal(f.calls[0].settings.switchModelsOnFlag, false, "the CLI does not go on with another model by itself");
    assert.equal(f.inputs.at(-1).type, "kill");
  });
}

test("an explicitly terminal assistant record may have no body", async (t) => {
  const f = fixture(t, "empty-terminal");
  const frames = await collect(f.query({ prompt: "hello", options: f.options }));
  assert.equal(frames.at(-1).subtype, "success");
  assert.equal(frames.at(-1).result, "");
});

test("Stop can finish a tool-only turn after the tool result has landed", async (t) => {
  const f = fixture(t, "tool-only");
  const frames = await collect(f.query({ prompt: "hello", options: f.options }));
  assert.deepEqual(
    frames.map((x) => x.type),
    ["system", "assistant", "assistant", "user", "result"],
  );
  assert.equal(frames.at(-1).result, "");
});

test("thinking preserves measured zero but never reports a partly known sum", async (t) => {
  const a = fixture(t, "known-zero");
  const b = fixture(t, "mixed-thinking");
  const c = fixture(t, "missing-usage");
  const results = await Promise.all([a, b, c].map((f) => collect(f.query({ prompt: "hello", options: f.options }))));
  assert.equal(results[0].at(-1).usage.output_tokens_details.thinking_tokens, 0);
  assert.equal(results[1].at(-1).usage.output_tokens_details, undefined);
  assert.deepEqual(results[1].at(-1).usage.cache_creation, {
    ephemeral_5m_input_tokens: 60,
    ephemeral_1h_input_tokens: 260,
  });
  assert.equal(results[2].at(-1).usage.output_tokens_details, undefined);
});

test("accepts the server extended-length cwd on Windows", { skip: process.platform !== "win32" }, async (t) => {
  const f = fixture(t, "success");
  const frames = [];
  for await (const frame of f.query({ prompt: "hello", options: { ...f.options, cwd: path.toNamespacedPath(f.cwd) } }))
    frames.push(frame);
  assert.equal(frames.at(-1)?.subtype, "success");
});

test("the turn watchdog pauses while a tool runs and still ends a silent turn", async (t) => {
  const f = fixture(t, "slow-tool", { turnMs: 300 });
  const frames = await collect(f.query({ prompt: "hello", options: f.options }));
  assert.equal(frames.at(-1).result, "DONE");
  const silent = fixture(t, "interrupt", { turnMs: 100 });
  await assert.rejects(collect(silent.query({ prompt: "hello", options: silent.options })), {
    code: "PTY_TURN_TIMEOUT",
  });
});

test("passes Harness MCP servers through and relays tool frames", async (t) => {
  const f = fixture(t, "mcp");
  const mcpServers = { harness: { command: "node", args: ["tools.mjs"] } };
  const frames = await collect(
    f.query({ prompt: "hello", options: { ...f.options, mcpServers, allowedTools: ["mcp__harness__*"] } }),
  );
  assert.deepEqual(
    frames.map((x) => x.type),
    ["system", "assistant", "assistant", "user", "assistant", "result"],
  );
  assert.equal(frames.at(-1).result, "DONE");
  const { args, settings, mcp } = f.calls[0];
  assert.deepEqual(mcp, { mcpServers });
  assert.equal(args[args.indexOf("--tools") + 1], "");
  assert.equal(args[args.indexOf("--allowedTools") + 1], "mcp__harness__*");
  assert.ok(!settings.hooks.PreToolUse);
});

test("resumes only the isolated transcript and does not replay old assistant rows", async (t) => {
  const f = fixture(t, "ok");
  const sid = "11111111-1111-4111-8111-111111111111";
  const options = { ...f.options, resume: sid };
  await assert.rejects(collect(f.query({ prompt: "hello", options })), { code: "PTY_RESUME_NOT_FOUND" });
  assert.equal(f.calls.length, 0);
  const transcript = transcriptOf(f, sid);
  fs.mkdirSync(path.dirname(transcript), { recursive: true });
  fs.writeFileSync(
    transcript,
    JSON.stringify({
      type: "assistant",
      message: { role: "assistant", id: "old", content: [{ type: "text", text: "Do not replay" }] },
    }) + "\n",
  );
  const frames = await collect(f.query({ prompt: "hello", options }));
  assert.equal(frames.at(-1).result, "OK");
  assert.equal(f.calls[0].args[f.calls[0].args.indexOf("--resume") + 1], sid);
  assert.ok(!f.calls[0].args.includes("--session-id"));

  const other = fixture(t, "other-project");
  fs.mkdirSync(path.dirname(transcriptOf(other, sid)), { recursive: true });
  fs.writeFileSync(transcriptOf(other, sid), "");
  await assert.rejects(collect(other.query({ prompt: "hello", options: { ...other.options, resume: sid } })), {
    code: "PTY_RESUME_NOT_FOUND",
  });
  assert.equal(other.inputs.length, 1, "the prompt does not go to another conversation");
});

const BEFORE_THE_PROMPT = ["trust", "login", "startup-timeout", "not-started", "garbage", "outside", "link"];
for (const [scenario, code, limit] of [
  ["trust", "PTY_WORKSPACE_UNTRUSTED"],
  ["login", "PTY_LOGIN_REQUIRED"],
  ["startup-timeout", "PTY_START_TIMEOUT", { bootMs: 50 }],
  ["not-started", "PTY_SPAWN_FAILED"],
  ["garbage", "PTY_PROTOCOL_ERROR"],
  ["outside", "PTY_TRANSCRIPT_UNSAFE"],
  ["link", "PTY_TRANSCRIPT_UNSAFE"],
  ["input-timeout", "PTY_PROMPT_TIMEOUT", { promptMs: 50 }],
  ["mismatch", "PTY_PROMPT_MISMATCH"],
  ["twice", "PTY_PROMPT_MISMATCH"],
  ["crash", "PTY_CLI_EXIT"],
  ["error", "PTY_API_FAILED"],
  ["question", "PTY_QUESTION"],
  ["rate", "PTY_RATE_LIMIT"],
  ["tool", "PTY_UNEXPECTED_TOOL"],
  ["row-rate", "PTY_RATE_LIMIT"],
  ["row-login", "PTY_LOGIN_REQUIRED"],
]) {
  test("PTY terminates and fails explicitly: " + scenario, async (t) => {
    const f = fixture(t, scenario, limit);
    await assert.rejects(collect(f.query({ prompt: "hello", options: f.options })), { code });
    assert.equal(f.inputs.at(-1).type, "kill");
    if (BEFORE_THE_PROMPT.includes(scenario)) assert.equal(f.inputs.length, 1);
  });
}

test("what the interactive CLI cannot do is refused before anything starts", async (t) => {
  for (const [change, code] of [
    [{ resumeSessionAt: "a1" }, "PTY_REWIND_UNAVAILABLE"],
    [{ forkSession: true }, "PTY_REWIND_UNAVAILABLE"],
    [{ persistSession: false }, "PTY_REWIND_UNAVAILABLE"],
    [{ hooks: {} }, "PTY_HANDOFF_UNAVAILABLE"],
    [{ pathToClaudeCodeExecutable: undefined }, "PTY_CLI_MISSING"],
    [{ resume: "../elsewhere" }, "PTY_INVALID_SESSION"],
  ]) {
    const f = fixture(t, "ok");
    await assert.rejects(collect(f.query({ prompt: "hello", options: { ...f.options, ...change } })), { code });
    assert.equal(f.calls.length, 0);
  }
});

test("a query that someone closes fails, and one that its caller stops just ends", async (t) => {
  const closed = fixture(t, "interrupt");
  const query = closed.query({ prompt: "hello", options: closed.options });
  const failure = assert.rejects(collect(query), { code: "PTY_QUERY_CLOSED" });
  await closed.prompted;
  await query.close();
  await failure;

  const stopped = fixture(t, "interrupt");
  const abortController = new AbortController();
  const frames = collect(stopped.query({ prompt: "hello", options: { ...stopped.options, abortController } }));
  await stopped.prompted;
  abortController.abort();
  assert.deepEqual(await frames, []);

  const unused = fixture(t, "ok");
  await unused.query({ prompt: "hello", options: unused.options }).close();
  assert.equal(unused.calls.length, 0);
  for (const { inputs } of [closed, stopped]) assert.equal(inputs.at(-1).type, "kill");
});

test("a PTY host that does not end is an error, for the turn and for everyone who closes it", async (t) => {
  const f = fixture(t, "stuck", { killMs: 20 });
  const query = f.query({ prompt: "hello", options: f.options });
  await assert.rejects(collect(query), { code: "PTY_EXIT_UNCONFIRMED" });
  await assert.rejects(query.close(), { code: "PTY_EXIT_UNCONFIRMED" });
  assert.equal(f.calls[0].host.killed, true);
  // A host that may still run keeps its files. A later bridge deletes them; here the test does.
  const files = launchFolder(f.calls[0]);
  assert.equal(fs.existsSync(files), true);
  fs.rmSync(files, { recursive: true });
});

test("self-check no-login is explicit and does not load SDK", async (t) => {
  const f = fixture(t, "ok");
  let count = 0;
  const options = {
    platform: "win32",
    cliExecutable: "C:/fake/claude.exe",
    inherited: { USERPROFILE: path.dirname(path.dirname(f.cfg)), CLAUDE_CODE_ENTRYPOINT: "inherited" },
    pythonCheck: async () => true,
    cliRunner: async (_exe, args, opts) => {
      count++;
      assert.equal(opts.env.CLAUDE_CONFIG_DIR, f.cfg);
      assert.equal(opts.env.CLAUDE_CODE_ENTRYPOINT, undefined);
      return args[0] === "--version"
        ? { code: 0, stdout: "2.1.332" }
        : { code: 1, stdout: '{"loggedIn":false,"private":"NEVER PRINT"}' };
    },
  };
  const check = await checkInteractiveCli(options);
  assert.equal(count, 2);
  assert.equal(check.code, "PTY_LOGIN_REQUIRED");
  assert.match(check.error, /claude auth login/);
  assert.doesNotMatch(check.error, /NEVER PRINT/);
  const selfcheck = await runSelfCheck({
    ...options,
    channel: INTERACTIVE,
    sdkModuleLoader: () => assert.fail("SDK fallback"),
  });
  assert.equal(selfcheck.preferred_transport, "none");
  await assert.rejects(supportedModels(INTERACTIVE), /the SDK is not called/);
});

test("session rejects unsupported modes, tools, forks, and steer; interrupt confirms kill", async (t) => {
  const f = fixture(t, "interrupt");
  const s = new ClaudeBridgeSession({
    channel: INTERACTIVE,
    interactiveQuery: f.query,
    sdkQueryLoader: () => assert.fail("SDK fallback"),
    selfCheckFn: async () => ({
      cli: { available: true, executable: "fake-claude.exe" },
      preferred_transport: "cli",
      warnings: [],
    }),
  });
  await s.initialize({ cwd: f.cwd, model: "claude-haiku-5-5" });
  await assert.rejects(s.sendTurn({ prompt: "hi", transport: "sdk" }), { code: "PTY_NO_SDK_FALLBACK" });
  await assert.rejects(s.sendTurn({ prompt: "hi", context_handoff: {} }), { code: "PTY_HANDOFF_UNAVAILABLE" });
  await assert.rejects(s.sendTurn({ prompt: "hi", resume_session_at: "a1" }), { code: "PTY_REWIND_UNAVAILABLE" });
  await assert.rejects(s.cache.keepalive(), { code: "PTY_KEEPALIVE_UNAVAILABLE" });
  await assert.rejects(s.sampleUsage(), { code: "PTY_FRESH_QUOTA_UNAVAILABLE" });
  const turn = await s.sendTurn({ prompt: "hi" });
  await assert.rejects(s.steer("new input"), { code: "PTY_STEER_UNAVAILABLE" });
  const ack = await s.interrupt();
  assert.equal(ack.transport, "cli");
  assert.equal(ack.receipt.mode, "process_terminated");
  assert.equal((await turn.completion).interrupted, true);
  assert.equal(f.inputs.at(-1).type, "kill");
  await s.stop();
});
