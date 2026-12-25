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

function fixture(t, scenario, options = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "claude-pty-test-"));
  const cwd = fs.realpathSync(root);
  t.after(() => fs.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 70 }));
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
  const cfg = path.join(root, ".harness", "claude-cli");
  function spawn(bin, args, spawnOpts) {
    const value = (k) => args[args.indexOf(k) + 1];
    const sid = value(args.includes("--resume") ? "--resume" : "--session-id");
    const transcript = path.join(cfg, "projects", cwd.replace(/[^a-zA-Z0-9]/g, "-"), sid + ".jsonl");
    const events = spawnOpts.env.HARNESS_PTY_EVENTS;
    const event = (event, extra = {}) =>
      fs.appendFileSync(events, JSON.stringify({ event, session_id: sid, prompt_id: "p1", ...extra }) + "\n");
    fs.mkdirSync(path.dirname(transcript), { recursive: true });
    calls.push({
      bin,
      args,
      env: spawnOpts.env,
      settings: JSON.parse(fs.readFileSync(value("--settings"), "utf8")),
      mcp: JSON.parse(fs.readFileSync(value("--mcp-config"), "utf8")),
    });
    const fake = new EventEmitter();
    fake.stdout = new PassThrough();
    fake.stderr = new PassThrough();
    let closed = false;
    const close = () => {
      if (!closed) {
        closed = true;
        queueMicrotask(() => fake.emit("close", 0));
      }
    };
    fake.kill = close;
    fake.stdin = new Writable({
      write(chunk, _, cb) {
        for (const line of String(chunk).trim().split("\n")) {
          const input = JSON.parse(line);
          inputs.push(input);
          if (input.type === "kill") {
            close();
            continue;
          }
          if (scenario === "input-timeout") continue;
          event("prompt", { matches: scenario !== "mismatch" });
          if (scenario === "error" || scenario === "rate") {
            event("failure", { kind: scenario === "rate" ? "rate_limit" : "overloaded" });
            continue;
          }
          if (scenario === "interrupt") continue;
          if (scenario === "crash") {
            fake.stdout.write('{"event":"exit","code":1}\n');
            close();
            continue;
          }
          const usage = {
            input_tokens: 42,
            output_tokens: 4,
            cache_read_input_tokens: 17,
            cache_creation_input_tokens: 160,
            cache_creation: { ephemeral_5m_input_tokens: 30, ephemeral_1h_input_tokens: 130 },
          };
          const row = (uuid, content, extra = {}) => ({
            type: "assistant",
            uuid,
            sessionId: sid,
            message: { role: "assistant", id: "request-1", model: "claude-haiku-5-5", content, usage, ...extra },
          });
          const append = (...rows) => fs.appendFileSync(transcript, rows.map((r) => JSON.stringify(r) + "\n").join(""));
          const tool = () => ({
            type: "tool_use",
            id: "tool",
            name: scenario === "tool" ? "Bash" : "mcp__harness__run_code",
          });
          const result = {
            type: "user",
            uuid: "result",
            sessionId: sid,
            message: { role: "user", content: [{ type: "tool_result", tool_use_id: "tool", content: "ran" }] },
          };
          const text = (s, extra) => row("text", [{ type: "text", text: s }], extra);
          append(row("thinking", [{ type: "thinking", thinking: "brief" }]));
          if (scenario === "slow-tool") {
            append(row("tool", [tool()]));
            setTimeout(() => {
              append(result, text("DONE", { id: "request-2" }));
              event("stop", { text_hash: stopTextHash("DONE") });
            }, 400);
            continue;
          }
          let expected = "OK";
          if (scenario === "late") {
            const line = JSON.stringify(text("OK"));
            fs.appendFileSync(transcript, line.slice(0, -4));
            setTimeout(() => fs.appendFileSync(transcript, line.slice(-4) + "\n"), 700);
          } else if (scenario === "empty-terminal") {
            append(row("end", [], { stop_reason: "end_turn" }));
            expected = "";
          } else if (["missing", "wrong-text", "legacy-incomplete"].includes(scenario)) {
            if (scenario === "wrong-text") append(text("other", { stop_reason: "end_turn" }));
          } else if (["tool", "mcp", "tool-only", "mixed-thinking", "missing-usage"].includes(scenario)) {
            append(row("tool", [tool()], { usage: { ...usage, output_tokens_details: { thinking_tokens: 0 } } }));
            if (scenario === "tool-only") {
              append(result);
              expected = "";
            } else if (scenario !== "tool") {
              expected = "DONE";
              setTimeout(
                () =>
                  append(
                    result,
                    text("DONE", { id: "request-2", ...(scenario === "missing-usage" ? { usage: undefined } : {}) }),
                  ),
                15,
              );
            }
          } else {
            append(
              text(
                "OK",
                scenario === "known-zero" ? { usage: { ...usage, output_tokens_details: { thinking_tokens: 0 } } } : {},
              ),
            );
          }
          if (scenario !== "no-quota")
            event("status", { usage: statusQuota({ five_hour: { used_percentage: 12, resets_at: 1_800_000_000 } }) });
          event("stop", scenario === "legacy-incomplete" ? {} : { text_hash: stopTextHash(expected) });
        }
        cb();
      },
    });
    queueMicrotask(() => {
      fake.stdout.write('{"event":"started","pid":123}\n');
      if (scenario === "trust")
        fs.writeFileSync(value("--screen"), "Quick safety check: Is this a project you created or one you trust?");
      if (!["trust", "startup-timeout"].includes(scenario))
        event("start", { transcript_path: transcript, model: "claude-haiku-5-5" });
    });
    return fake;
  }
  const query = createInteractiveQuery({
    buildCliArgs,
    leanEnv: LEAN_ENV,
    env,
    spawn,
    python: "fake-python",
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
    calls,
    inputs,
    query,
    cwd,
    cfg,
    options: {
      cwd,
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
  assert.match(
    path.basename(path.dirname(args[args.indexOf("--mcp-config") + 1])),
    new RegExp("^harness-claude-pty-" + process.pid + "-"),
  );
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
  const transcript = path.join(f.cfg, "projects", f.cwd.replace(/[^a-zA-Z0-9]/g, "-"), sid + ".jsonl");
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
});

for (const [scenario, code, limit] of [
  ["trust", "PTY_WORKSPACE_UNTRUSTED"],
  ["startup-timeout", "PTY_START_TIMEOUT", { bootMs: 50 }],
  ["input-timeout", "PTY_PROMPT_TIMEOUT", { promptMs: 50 }],
  ["mismatch", "PTY_PROMPT_MISMATCH"],
  ["crash", "PTY_CLI_EXIT"],
  ["error", "PTY_API_FAILED"],
  ["rate", "PTY_RATE_LIMIT"],
  ["tool", "PTY_UNEXPECTED_TOOL"],
]) {
  test("PTY terminates and fails explicitly: " + scenario, async (t) => {
    const f = fixture(t, scenario, limit);
    await assert.rejects(collect(f.query({ prompt: "hello", options: f.options })), { code });
    assert.equal(f.inputs.at(-1).type, "kill");
    if (scenario === "trust" || scenario === "startup-timeout") assert.equal(f.inputs.length, 1);
  });
}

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
  await assert.rejects(supportedModels(INTERACTIVE), /不调用 SDK/);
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
