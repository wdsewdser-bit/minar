// What a strip removes from a transcript, and when a session may strip. The tests only use temporary directories, never
// ~/.claude.

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";
import { stripTailFile } from "../tail-strip/apply.mjs";
import { StripForbiddenError } from "../tail-strip/errors.mjs";
import { isRealUserEntry, parseTranscriptJsonl, stripTailFromEntries } from "../tail-strip/plan.mjs";
import { makeTempDir, makeTwoTurnTranscript, OK_SELFCHECK, writeJsonl } from "./strip-fixture.mjs";

test("tail_strip_is_off_until_the_host_turns_it_on", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "default-off.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());

  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    selfCheckFn: OK_SELFCHECK,
  });
  const initRes = await session.initialize();
  assert.equal(session.enableThinkingTailStrip, false);
  assert.equal(initRes.capabilities.can_tail_strip_thinking, false);
  assert.equal(initRes.capabilities.thinking_counts_in_later_input, true);

  await assert.rejects(
    () => session.stripTail(),
    (err) => err.code === "TAIL_STRIP_DISABLED",
  );
  await session.stop();
});

test("the host switch in initialize decides whether a strip runs", async (t) => {
  for (const enabled of [false, true]) {
    const dir = makeTempDir(t);
    const file = path.join(dir, "host-switch.jsonl");
    writeJsonl(file, makeTwoTurnTranscript());
    const before = fs.readFileSync(file, "utf8");
    const session = new ClaudeBridgeSession({ cwd: dir, transcriptPath: file, selfCheckFn: OK_SELFCHECK });
    t.after(() => session.stop());
    const { capabilities } = await session.initialize({ enable_thinking_tail_strip: enabled });
    assert.equal(capabilities.can_tail_strip_thinking, enabled);
    if (enabled) assert.equal((await session.stripTail()).changed, true);
    else await assert.rejects(() => session.stripTail(), { code: "TAIL_STRIP_DISABLED" });
    assert.equal(fs.readFileSync(file, "utf8") !== before, enabled);
  }
});

test("tail_strip_normal_removes_only_tail_thinking_and_relinks_parentUuid", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "sess.jsonl");
  const backupDir = path.join(dir, "backups");
  writeJsonl(file, makeTwoTurnTranscript());

  const res = stripTailFile(file, {
    guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
    backupDir,
  });

  assert.equal(res.changed, true);
  assert.equal(res.strippedBlocks, 1);
  assert.equal(res.droppedEntries, 1);
  assert.ok(res.backupPath && fs.existsSync(res.backupPath));
  assert.equal(res.backupPath.startsWith(backupDir), true);

  const after = parseTranscriptJsonl(fs.readFileSync(file, "utf8"));
  assert.equal(after.find((e) => e.uuid === "a1-think").message.content[0].type, "thinking");
  assert.equal(
    after.find((e) => e.uuid === "a2-think"),
    undefined,
  );
  assert.equal(after.find((e) => e.uuid === "a2-text").parentUuid, "u2");
});

test("tail_strip_tool_call_turn_and_tool_result_with_system_reminder_text", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "tool-turn.jsonl");
  const entries = [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Old turn" } },
    {
      type: "assistant",
      uuid: "a1-t",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "old" }] },
    },
    {
      type: "assistant",
      uuid: "a1-x",
      parentUuid: "a1-t",
      message: { id: "m1", role: "assistant", content: [{ type: "text", text: "Old ans" }] },
    },
    { type: "user", uuid: "u2", parentUuid: "a1-x", message: { role: "user", content: "Use tool then reply" } },
    {
      type: "assistant",
      uuid: "a2-th1",
      parentUuid: "u2",
      message: { id: "m2", role: "assistant", content: [{ type: "thinking", thinking: "pre-tool" }] },
    },
    {
      type: "assistant",
      uuid: "a2-txt1",
      parentUuid: "a2-th1",
      message: {
        id: "m2",
        role: "assistant",
        content: [
          { type: "text", text: "Calling tool" },
          { type: "tool_use", id: "tu1", name: "mcp__harness__edit", input: {} },
        ],
      },
    },
    // Claude Code often adds a <system-reminder> text to a tool result: that is no message of the user.
    {
      type: "user",
      uuid: "u2-tr",
      parentUuid: "a2-txt1",
      message: {
        role: "user",
        content: [
          { type: "tool_result", tool_use_id: "tu1", content: [{ type: "text", text: "done" }] },
          { type: "text", text: "<system-reminder>tool completed</system-reminder>" },
        ],
      },
    },
    {
      type: "assistant",
      uuid: "a2-th2",
      parentUuid: "u2-tr",
      message: {
        id: "m3",
        role: "assistant",
        content: [
          { type: "redacted_thinking", data: "x" },
          { type: "text", text: "Final ans" },
        ],
      },
    },
  ];
  assert.equal(isRealUserEntry(entries[6]), false);
  writeJsonl(file, entries);

  const res = stripTailFile(file, {
    guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
  });

  assert.equal(res.changed, true);
  assert.equal(res.strippedBlocks, 2);
  assert.equal(res.droppedEntries, 1);

  const after = parseTranscriptJsonl(fs.readFileSync(file, "utf8"));
  assert.equal(after.find((e) => e.uuid === "a1-t").message.content[0].type, "thinking");
  assert.equal(
    after.find((e) => e.uuid === "a2-th1"),
    undefined,
  );
  assert.equal(after.find((e) => e.uuid === "a2-txt1").parentUuid, "u2");
  assert.deepEqual(after.find((e) => e.uuid === "a2-th2").message.content, [{ type: "text", text: "Final ans" }]);
});

test("tail_strip_image_only_tail_turn_preserves_prior_turn_thinking", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "image-turn.jsonl");
  const entries = [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Turn 1" } },
    {
      type: "assistant",
      uuid: "a1-th",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "cached-turn1-think" }] },
    },
    {
      type: "assistant",
      uuid: "a1-tx",
      parentUuid: "a1-th",
      message: { id: "m1", role: "assistant", content: [{ type: "text", text: "Turn 1 reply" }] },
    },
    // Only an image, no text: still the last message of the user, so the thinking of turn 1 stays.
    {
      type: "user",
      uuid: "u2-img",
      parentUuid: "a1-tx",
      message: {
        role: "user",
        content: [{ type: "image", source: { type: "base64", media_type: "image/png", data: "abc" } }],
      },
    },
    {
      type: "assistant",
      uuid: "a2-th",
      parentUuid: "u2-img",
      message: {
        id: "m2",
        role: "assistant",
        content: [
          { type: "thinking", thinking: "turn2-think" },
          { type: "text", text: "I see image" },
        ],
      },
    },
  ];
  assert.equal(isRealUserEntry(entries[3]), true);
  writeJsonl(file, entries);

  const res = stripTailFile(file, {
    guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
  });
  assert.equal(res.strippedBlocks, 1);

  const after = parseTranscriptJsonl(fs.readFileSync(file, "utf8"));
  // The thinking of turn 1 is cached and stays as it is.
  assert.equal(after.find((e) => e.uuid === "a1-th").message.content[0].thinking, "cached-turn1-think");
  assert.deepEqual(after.find((e) => e.uuid === "a2-th").message.content, [{ type: "text", text: "I see image" }]);
});

test("an answer without content in the last turn does not undo the strip", (t) => {
  const file = path.join(makeTempDir(t), "empty-content.jsonl");
  const entries = makeTwoTurnTranscript();
  const empty = {
    type: "assistant",
    uuid: "a2-empty",
    parentUuid: "a2-text",
    message: { role: "assistant", content: [] },
  };
  writeJsonl(file, [...entries, empty]);
  assert.equal(stripTailFile(file).changed, true);
  assert.deepEqual(parseTranscriptJsonl(fs.readFileSync(file, "utf8")).at(-1), empty);
});

test("tail_strip_refuses_unclosed_tool_use_in_transcript_tail", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "unclosed-tool.jsonl");
  const entries = [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Run tool" } },
    {
      type: "assistant",
      uuid: "a1-th",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "plan" }] },
    },
    {
      type: "assistant",
      uuid: "a1-tu",
      parentUuid: "a1-th",
      message: {
        id: "m1",
        role: "assistant",
        content: [{ type: "tool_use", id: "tu-open", name: "mcp__harness__edit", input: {} }],
      },
    },
  ];
  writeJsonl(file, entries);
  const original = fs.readFileSync(file, "utf8");

  assert.throws(
    () =>
      stripTailFile(file, {
        guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
      }),
    (err) => err instanceof StripForbiddenError && err.code === "STRIP_FORBIDDEN_IN_STATE",
  );
  assert.equal(fs.readFileSync(file, "utf8"), original);
});

test("tail_strip_preserves_protected_last_assistant_uuid_and_terminal_tip", () => {
  const entries = [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Prompt" } },
    {
      type: "assistant",
      uuid: "a-only-think",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "only" }] },
    },
  ];
  // The last entry has nothing but thinking, and its uuid is protected: it must not go.
  const res = stripTailFromEntries(entries, { protectedUuids: ["a-only-think"] });
  assert.equal(res.changed, false);
  assert.equal(res.entries.length, 2);
  assert.equal(res.entries[1].uuid, "a-only-think");
});

test("tail_strip_refused_during_gated_and_active_tool_loop", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "gated.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, "utf8");

  let releaseGate;
  const gateWait = new Promise((r) => {
    releaseGate = r;
  });

  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    enableThinkingTailStrip: true,
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-gate" };
        yield {
          type: "assistant",
          uuid: "a-tool",
          message: {
            id: "m-t",
            role: "assistant",
            content: [{ type: "tool_use", id: "tu-99", name: "wait_gate", input: {} }],
          },
        };
        await gateWait;
        yield {
          type: "user",
          message: { role: "user", content: [{ type: "tool_result", tool_use_id: "tu-99", content: "ok" }] },
        };
        yield { type: "result", subtype: "success", session_id: "s-gate", result: "done", is_error: false };
      })(),
  });

  await session.initialize();
  const turn = await session.sendTurn({ prompt: "run tool" });

  await new Promise((resolve) => {
    const check = () => (session.state === SessionState.GATED ? resolve() : setTimeout(check, 5));
    check();
  });

  assert.equal(session.pendingTools.hasOpenTools(), true);
  await assert.rejects(
    () => session.stripTail(),
    (err) => err instanceof StripForbiddenError && err.code === "STRIP_FORBIDDEN_IN_STATE",
  );
  assert.equal(fs.readFileSync(file, "utf8"), originalRaw);
  assert.equal(fs.readdirSync(dir).filter((f) => f.includes(".bak-")).length, 0);

  releaseGate();
  await turn.completion;
  assert.equal(session.state, SessionState.IDLE);

  const okRes = await session.stripTail();
  assert.equal(okRes.changed, true);
  await session.stop();
});

test("strip_tail_and_cache_keepalive_await_pending_quota_drains", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "quota-drain.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());

  let releaseQuota;
  let quotaGate = new Promise((resolve) => {
    releaseQuota = resolve;
  });
  let queryCount = 0;

  const session = new ClaudeBridgeSession({
    cwd: dir,
    model: "haiku",
    transcriptPath: file,
    enableThinkingTailStrip: true,
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: ({ options }) => {
      queryCount += 1;
      if (options.forkSession) {
        return (async function* () {
          yield {
            type: "assistant",
            session_id: "s-drain",
            message: {
              id: "ka-1",
              content: [{ type: "text", text: "OK" }],
              usage: { input_tokens: 1, output_tokens: 1, cache_read_input_tokens: 100 },
            },
          };
          yield {
            type: "result",
            session_id: "s-drain",
            is_error: false,
            result: "OK",
            usage: { input_tokens: 1, output_tokens: 1, cache_read_input_tokens: 100 },
          };
        })();
      }
      const gate = quotaGate;
      const gen = (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-drain" };
        yield {
          type: "assistant",
          uuid: "a-drain",
          session_id: "s-drain",
          message: {
            id: "m-drain",
            model: "claude-haiku-5-5",
            content: [{ type: "text", text: "done" }],
            usage: { input_tokens: 10, output_tokens: 2, cache_read_input_tokens: 5000 },
          },
        };
        yield {
          type: "result",
          session_id: "s-drain",
          is_error: false,
          result: "done",
          usage: { input_tokens: 10, output_tokens: 2, cache_read_input_tokens: 5000 },
        };
      })();
      gen.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET = async () => {
        await gate;
        return { five_hour: { utilization: 12, resets_at: "2030-01-01T00:00:00Z" } };
      };
      gen.close = () => {};
      return gen;
    },
  });
  t.after(() => session.stop());
  await session.initialize();

  const turn = await session.sendTurn({ prompt: "work", quota_run_id: "run-drain-1" });
  await turn.completion;
  assert.equal(session.state, SessionState.IDLE);

  // Immediately invoke stripTail while #quotaDrains is still active; release after 80ms.
  setTimeout(() => releaseQuota(), 80);
  const stripRes = await session.stripTail({ drain_timeout_ms: 1500 });
  assert.equal(stripRes.changed, true);
  assert.equal(stripRes.strippedBlocks, 1);

  // Verify cacheKeepalive also awaits an active pending quota drain instead of failing with KEEPALIVE_NO_BASELINE.
  quotaGate = new Promise((resolve) => {
    releaseQuota = resolve;
  });
  const turn2 = await session.sendTurn({ prompt: "work 2", quota_run_id: "run-drain-2" });
  await turn2.completion;
  assert.equal(session.state, SessionState.IDLE);
  setTimeout(() => releaseQuota(), 80);
  const ka = await session.cache.keepalive({ timeout_ms: 5000 });
  assert.equal(ka.usage.cache_read_input_tokens, 100);
  assert.equal(queryCount, 3);
});

const entry = (type, uuid, parentUuid, content) => ({ type, uuid, parentUuid, message: { role: type, content } });
function toolTurnTranscript() {
  return [
    entry("user", "old-u", null, "previous completed turn"),
    entry("assistant", "old-a", "old-u", [
      { type: "thinking", thinking: "older thought", signature: "old-sig" },
      { type: "text", text: "older answer" },
    ]),
    entry("user", "u", "old-a", "run two tools"),
    entry("assistant", "a-tool", "u", [
      { type: "thinking", thinking: "already included in the second tool request", signature: "sig" },
      { type: "tool_use", id: "tool-1", name: "bash", input: { command: "fixture only" } },
    ]),
    entry("user", "tool-result", "a-tool", [
      { type: "tool_result", tool_use_id: "tool-1", content: "exit 3" },
      { type: "text", text: "tool reminder" },
    ]),
    entry("assistant", "final", "tool-result", [
      { type: "thinking", thinking: "last response thought", signature: "sig2" },
      { type: "text", text: "done" },
    ]),
  ];
}
// The messages of the entries, not the bytes that the CLI sends.
const bytes = (entries) => Buffer.from(JSON.stringify(entries.map((e) => e.message)));

test("a strip changes messages that an earlier request of the tool loop had", () => {
  const before = toolTurnTranscript(),
    saved = JSON.stringify(before);
  const knownPriorInput = bytes(before.slice(0, 5)); // request that generated final already consumed these
  const plan = stripTailFromEntries(before, { protectedUuids: ["a-tool", "final"] });
  const priorAfter = bytes(plan.entries.slice(0, 5));
  assert.equal(plan.lastRealUserIdx, 2); // tool_result is NOT a new real user boundary
  assert.equal(plan.strippedBlocks, 2);
  assert.notDeepEqual(knownPriorInput, priorAfter);
  assert.deepEqual(plan.entries.slice(0, 3), before.slice(0, 3));
  assert.deepEqual(plan.entries[4].message, before[4].message); // no tool-result/report-tail stripping
  assert.equal(JSON.stringify(before), saved); // pure helper never mutates the caller
  assert.equal(
    plan.entries[3].message.content.some((b) => b.type === "thinking"),
    false,
  );
});

test("the next message of the user keeps the turn before it as it is", () => {
  const before = toolTurnTranscript();
  before.push(entry("user", "next-user", "final", "next turn"));
  const plan = stripTailFromEntries(before);
  assert.equal(plan.changed, false);
  assert.deepEqual(bytes(plan.entries), bytes(before));
});

test("tail_strip_idle_alone_does_not_authorize_a_live_cli_process_or_query", () => {
  const file = new URL("../fixtures/sanitized/10-rw-rewound.jsonl", import.meta.url);
  const original = fs.readFileSync(file, "utf8");
  for (const guard of [
    { state: "Idle", activeProcess: { pid: 123 }, activeQuery: null, hasOpenTools: false },
    { state: "Idle", activeProcess: null, activeQuery: {}, hasOpenTools: false },
    { state: "Requesting", activeProcess: null, activeQuery: null, hasOpenTools: false },
  ])
    assert.throws(() => stripTailFile(file, { guard }), { code: "STRIP_FORBIDDEN_IN_STATE" });
  assert.equal(fs.readFileSync(file, "utf8"), original);
});

// The page is wrapped, so line breaks count as spaces.
const protocolPage = () =>
  fs
    .readFileSync(new URL("../../../docs/development/claude-bridge-protocol.md", import.meta.url), "utf8")
    .replace(/\s+/g, " ");

test("tail_strip_protocol_documents_idle_exited_process_and_bridge_only_lock_constraint", () => {
  const doc = protocolPage();
  assert.match(doc, /only in .Idle. after the session's CLI process has exited/);
  assert.match(doc, /only serializes this bridge's own strippers/);
  assert.match(doc, /CLI appenders do not hold it/);
});

test("tail_strip_protocol_does_not_claim_off_by_default_while_host_presets_enable_it", () => {
  const doc = protocolPage();
  const features = fs.readFileSync(new URL("../../../crates/types/src/features.rs", import.meta.url), "utf8");
  const preset = (name) =>
    features.match(new RegExp(`fn ${name}\\(\\)[\\s\\S]*?enable_thinking_tail_strip: (true|false)`))?.[1];
  assert.equal(preset("ultra_saver"), "true");
  assert.equal(preset("balanced"), "true");
  assert.equal(preset("vanilla_classic"), "false");
  assert.match(features, /impl Default for HarnessFeatures[\s\S]*?Self::ultra_saver\(\)/);
  assert.doesNotMatch(doc, /opt-in `\.jsonl` tail stripping|off by default per/);
  assert.match(doc, /on in the default `ultra_saver` preset and in `balanced`, off in `vanilla_classic`/);
});
