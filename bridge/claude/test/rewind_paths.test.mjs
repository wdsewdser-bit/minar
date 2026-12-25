// 闪回双路径回归测试与参数校验（可注入假 SDK / 假 CLI + 脱敏夹具，零真实网络请求）。
// Rewind dual-path regression tests & arg validation (injectable fake SDK/CLI + sanitized fixtures, zero network calls).

import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { PassThrough } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ClaudeBridgeSession, SessionState } from "../session.mjs";
import { writeRewindFixture } from "./rewind_fixture.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SANITIZED_DIR = path.resolve(HERE, "..", "fixtures", "sanitized");

function loadSanitizedLines(filename) {
  return fs
    .readFileSync(path.join(SANITIZED_DIR, filename), "utf8")
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l));
}

function createFakeCliChild(eventsToEmit) {
  const child = new EventEmitter();
  child.stdin = new PassThrough();
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.killed = false;
  child.kill = () => {
    child.killed = true;
    child.emit("close", 0, "SIGTERM");
  };

  setImmediate(() => {
    for (const ev of eventsToEmit) {
      child.stdout.write(JSON.stringify(ev) + "\n");
    }
    child.stdout.end();
    child.emit("close", 0, null);
  });

  return child;
}

test("rewind_primary_path_uses_agent_sdk_resumeSessionAt_and_forwards_cli_exe", async (t) => {
  const sdkCalls = [];
  const fixtureEvents = loadSanitizedLines("10-rw-rewound.jsonl");
  const cliSpawnCalls = [];

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    cliExecutable: "C:/fake/claude.exe",
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
      cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: "sdk",
      can_tail_strip_thinking: true,
      warnings: [],
    }),
    sdkQuery: ({ prompt, options }) => {
      sdkCalls.push({ prompt, options });
      return (async function* () {
        for (const ev of fixtureEvents) yield ev;
      })();
    },
    cliSpawn: (...args) => {
      cliSpawnCalls.push(args);
      return createFakeCliChild(fixtureEvents);
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, true);
  assert.equal(initRes.preferred_transport, "sdk");

  const seed = await session.sendTurn({ prompt: "seed" });
  const safe = await seed.completion;
  sdkCalls.length = 0;
  const turn = await session.sendTurn({
    prompt: "What was the code word?",
    session_id: safe.session_id,
    resume_session_at: safe.safe_rewind_anchor,
    transcript_path: writeRewindFixture(t, safe.session_id, fixtureEvents),
    resume_drops_turn: "drop-turn-t2",
  });
  const summary = await turn.completion;

  assert.equal(turn.transport, "sdk");
  assert.equal(turn.rewind_used, true);
  assert.equal(sdkCalls.length, 1);
  assert.equal(cliSpawnCalls.length, 0);
  assert.equal(sdkCalls[0].options.resume, safe.session_id);
  assert.equal(sdkCalls[0].options.resumeSessionAt, safe.safe_rewind_anchor);
  assert.equal(sdkCalls[0].options.resumeDropsTurn, "drop-turn-t2");
  assert.equal(sdkCalls[0].options.pathToClaudeCodeExecutable, "C:/fake/claude.exe");
  assert.equal(summary.is_error, false);
  assert.equal(session.state, SessionState.IDLE);
  await session.stop();
});

test("rewind_fallback_path_uses_cli_resume_session_at_when_sdk_unavailable", async (t) => {
  const emittedEvents = [];
  const cliCalls = [];
  const fixtureEvents = loadSanitizedLines("10-rw-rewound.jsonl");

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    cliExecutable: "C:/fake/claude.exe",
    emitEvent: (ev) => emittedEvents.push(ev),
    sdkModuleLoader: async () => {
      throw new Error("SDK missing");
    },
    cliRunner: async (_exe, args) => {
      if (args.includes("--version")) return { code: 0, stdout: "2.1.319", stderr: "" };
      return { code: 1, stdout: "", stderr: "Error: --resume-session-at requires --resume" };
    },
    cliSpawn: (exe, args) => {
      cliCalls.push({ exe, args });
      return createFakeCliChild(fixtureEvents);
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, true);
  assert.equal(initRes.preferred_transport, "cli");
  assert.ok(emittedEvents.some((e) => e.event === "warning" && e.data.code === "SDK_UNAVAILABLE_OR_NO_REWIND"));

  const seed = await session.sendTurn({ prompt: "seed" });
  const safe = await seed.completion;
  cliCalls.length = 0;
  const turn = await session.sendTurn({
    prompt: "What was the code word?",
    session_id: safe.session_id,
    resume_session_at: safe.safe_rewind_anchor,
    transcript_path: writeRewindFixture(t, safe.session_id, fixtureEvents),
  });
  const summary = await turn.completion;

  assert.equal(turn.transport, "cli");
  assert.equal(cliCalls.length, 1);
  const args = cliCalls[0].args;
  assert.equal(args[args.indexOf("--resume") + 1], safe.session_id);
  assert.equal(args[args.indexOf("--resume-session-at") + 1], safe.safe_rewind_anchor);
  assert.equal(summary.is_error, false);
  await session.stop();
});

test("rewind_both_unavailable_degrades_with_warning_and_rejects_missing_session_id", async () => {
  const emittedEvents = [];

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    emitEvent: (ev) => emittedEvents.push(ev),
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({
      available: true,
      version: "0.1.0",
      resume_session_at_supported: false,
      error: "unsupported",
    }),
    cliRunner: async (_exe, args) => {
      if (args.includes("--version")) return { code: 0, stdout: "1.0.0", stderr: "" };
      return { code: 1, stdout: "", stderr: "error: unknown option '--resume-session-at'" };
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, false);
  assert.ok(emittedEvents.some((e) => e.event === "warning" && e.data.code === "REWIND_UNAVAILABLE_DEGRADED"));

  // 缺 session_id 必须拒绝
  await assert.rejects(
    () => session.sendTurn({ prompt: "rewind no sid", resume_session_at: "anchor-1" }),
    (err) => err.code === "INVALID_ARGUMENT",
  );

  // rewind_available=false 时带 session_id 也必须拒绝
  await assert.rejects(
    () => session.sendTurn({ prompt: "rewind attempt", session_id: "sess-rw-3", resume_session_at: "anchor-uuid-t3" }),
    (err) => err.code === "REWIND_UNAVAILABLE",
  );
  assert.equal(session.state, SessionState.IDLE);
  await session.stop();
});

test("rewind_anchor_tool_use_tool_result_pure_thinking_tail_and_unsafe_rejection", async (t) => {
  const sdkCalls = [];
  let scenario = 1;

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
      cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: "sdk",
      can_tail_strip_thinking: false,
      warnings: [],
    }),
    sdkQuery: ({ prompt, options }) => {
      sdkCalls.push({ prompt, options });
      if (scenario === 1) {
        // tool_use(A) -> tool_result -> pure thinking(B): B is last, but not a rewind anchor.
        return (async function* () {
          yield { type: "system", subtype: "init", session_id: "s-anchor-1" };
          yield {
            type: "assistant",
            uuid: "A-tool-use",
            message: {
              id: "m1",
              role: "assistant",
              content: [{ type: "tool_use", id: "tu-1", name: "mcp__harness__read", input: {} }],
            },
          };
          yield {
            type: "user",
            message: { role: "user", content: [{ type: "tool_result", tool_use_id: "tu-1", content: "ok" }] },
          };
          yield {
            type: "assistant",
            uuid: "B-pure-thinking",
            message: { id: "m2", role: "assistant", content: [{ type: "thinking", thinking: "after tool" }] },
          };
          yield { type: "result", subtype: "success", session_id: "s-anchor-1", result: "done", is_error: false };
        })();
      }
      // scenario 2: T0(已闭合) -> tool_use(A2 未闭合) 结束
      return (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-anchor-1" };
        yield {
          type: "assistant",
          uuid: "T0-closed",
          message: { id: "m3", role: "assistant", content: [{ type: "text", text: "before tool" }] },
        };
        yield {
          type: "assistant",
          uuid: "A2-unclosed-tool",
          message: {
            id: "m4",
            role: "assistant",
            content: [{ type: "tool_use", id: "tu-2", name: "mcp__harness__edit", input: {} }],
          },
        };
        yield {
          type: "result",
          subtype: "error_during_execution",
          session_id: "s-anchor-1",
          result: "interrupted",
          is_error: true,
        };
      })();
    },
  });

  const transcript = writeRewindFixture(t, "s-anchor-1", [
    "T0-closed",
    { type: "assistant", uuid: "B-pure-thinking", message: { content: [{ type: "thinking" }] } },
    { type: "assistant", uuid: "A2-unclosed-tool", message: { content: [{ type: "tool_use", id: "tu-2" }] } },
  ]);
  await session.initialize({ transcript_path: transcript });

  const t1 = await session.sendTurn({ prompt: "turn 1" });
  const s1 = await t1.completion;
  assert.equal(s1.last_assistant_uuid, "B-pure-thinking");
  assert.equal(s1.safe_rewind_anchor, null);
  assert.equal(s1.assistant_uuids.find((u) => u.uuid === "B-pure-thinking").tool_closed, true);
  assert.equal(s1.assistant_uuids.find((u) => u.uuid === "B-pure-thinking").rewind_safe, false);
  await assert.rejects(
    () =>
      session.sendTurn({
        prompt: "pure thinking is not a checkpoint",
        session_id: s1.session_id,
        resume_session_at: "B-pure-thinking",
      }),
    (e) => e.code === "UNSAFE_REWIND_ANCHOR",
  );

  scenario = 2;
  const t2 = await session.sendTurn({ prompt: "turn 2", session_id: "s-anchor-1" });
  const s2 = await t2.completion;
  assert.equal(s2.last_assistant_uuid, "A2-unclosed-tool");
  assert.equal(s2.safe_rewind_anchor, "T0-closed");

  // 禁止直接闪回到未闭合 tool_use 的 A2-unclosed-tool
  await assert.rejects(
    () => session.sendTurn({ prompt: "bad rewind", session_id: "s-anchor-1", resume_session_at: "A2-unclosed-tool" }),
    (err) => err.code === "UNSAFE_REWIND_ANCHOR",
  );

  // use_safe_anchor 自动选取经过工具闭合检查的 T0-closed
  scenario = 1;
  const t3 = await session.sendTurn({ prompt: "safe rewind", session_id: "s-anchor-1", use_safe_anchor: true });
  await t3.completion;
  assert.equal(sdkCalls.at(-1).options.resumeSessionAt, "T0-closed");
  await session.stop();
});
