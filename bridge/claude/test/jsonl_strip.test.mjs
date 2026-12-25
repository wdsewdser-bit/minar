// 尾部剥离回归、边界与反例测试（仅用 os.tmpdir()，绝不读写 ~/.claude）。
// Tail-strip regression & negative tests (strictly uses os.tmpdir(), never reads/writes ~/.claude).

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";
import { stripTailFile } from "../tail-strip/apply.mjs";
import { StripConcurrentWriteError, StripForbiddenError, StripVerificationError } from "../tail-strip/errors.mjs";
import { isRealUserEntry, parseTranscriptJsonl, stripTailFromEntries } from "../tail-strip/plan.mjs";
import { verifyPostStripCacheHit } from "../tail-strip/verify.mjs";

const OK_SELFCHECK = async () => ({
  checked_at: Date.now(),
  sdk: { available: true, version: "0.3.325", resume_session_at_supported: true, error: null },
  cli: { available: true, version: "2.1.319", resume_session_at_supported: true, error: null },
  rewind_available: true,
  preferred_transport: "sdk",
  can_tail_strip_thinking: true,
  warnings: [],
});

function makeTempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "hbridge-strip-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function writeJsonl(filePath, entries) {
  fs.writeFileSync(filePath, entries.map((e) => JSON.stringify(e)).join("\n") + "\n", "utf8");
}

function makeTwoTurnTranscript() {
  return [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Turn 1 question" } },
    {
      type: "assistant",
      uuid: "a1-think",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "secret1", signature: "sig1" }] },
    },
    {
      type: "assistant",
      uuid: "a1-text",
      parentUuid: "a1-think",
      message: { id: "m1", role: "assistant", content: [{ type: "text", text: "Answer 1" }] },
    },
    {
      type: "user",
      uuid: "u2",
      parentUuid: "a1-text",
      message: { role: "user", content: [{ type: "text", text: "Turn 2 question" }] },
    },
    {
      type: "assistant",
      uuid: "a2-think",
      parentUuid: "u2",
      message: { id: "m2", role: "assistant", content: [{ type: "thinking", thinking: "secret2", signature: "sig2" }] },
    },
    {
      type: "assistant",
      uuid: "a2-text",
      parentUuid: "a2-think",
      message: { id: "m2", role: "assistant", content: [{ type: "text", text: "Answer 2" }] },
    },
  ];
}

test("jsonl_strip_disabled_by_default_per_handoff_architecture_decision_1", async (t) => {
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

test("jsonl_strip_normal_removes_only_tail_thinking_and_relinks_parentUuid", (t) => {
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

test("jsonl_strip_tool_call_turn_and_tool_result_with_system_reminder_text", (t) => {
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
    // Claude Code 的 tool_result 常附带 <system-reminder> text 块，绝不可误判为真实用户输入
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

test("jsonl_strip_image_only_tail_turn_preserves_prior_turn_thinking", (t) => {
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
    // 纯图片用户输入（无 text 块），必须被识别为最后一轮真实输入，不得误删 Turn 1 思考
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
  // 第一轮思考完整保留 / Turn 1 cached thinking must remain untouched
  assert.equal(after.find((e) => e.uuid === "a1-th").message.content[0].thinking, "cached-turn1-think");
  assert.deepEqual(after.find((e) => e.uuid === "a2-th").message.content, [{ type: "text", text: "I see image" }]);
});

test("jsonl_strip_refuses_unclosed_tool_use_in_transcript_tail", (t) => {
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

test("jsonl_strip_preserves_protected_last_assistant_uuid_and_terminal_tip", () => {
  const entries = [
    { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "Prompt" } },
    {
      type: "assistant",
      uuid: "a-only-think",
      parentUuid: "u1",
      message: { id: "m1", role: "assistant", content: [{ type: "thinking", thinking: "only" }] },
    },
  ];
  // 链尾纯思考条目 / 受保护 last_assistant_uuid 不可被物理抹除
  const res = stripTailFromEntries(entries, { protectedUuids: ["a-only-think"] });
  assert.equal(res.changed, false);
  assert.equal(res.entries.length, 2);
  assert.equal(res.entries[1].uuid, "a-only-think");
});

test("jsonl_strip_verification_failure_auto_restores_from_backup_and_warns", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "corrupt-check.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, "utf8");

  const corruptedFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes(".tmp-")) {
        const bad =
          makeTwoTurnTranscript()
            .slice(0, 2)
            .map((e) => JSON.stringify(e))
            .join("\n") + "\n";
        return fs.writeFileSync(p, bad, enc);
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    enableThinkingTailStrip: true,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: OK_SELFCHECK,
    fsOps: corruptedFs,
  });
  await session.initialize();

  await assert.rejects(
    () => session.stripTail(),
    (err) => err instanceof StripVerificationError && err.details.restored === true,
  );
  assert.equal(fs.readFileSync(file, "utf8"), originalRaw);
  assert.ok(warnings.some((w) => w.data.code === "TAIL_STRIP_VERIFICATION_FAILED_RESTORED"));
  await session.stop();
});

test("jsonl_strip_mid_write_failure_keeps_original_intact_and_cleans_temp", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "midwrite.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, "utf8");

  const failingFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes(".tmp-")) {
        fs.writeFileSync(p, '{"partial":', enc);
        throw new Error("Simulated ENOSPC mid-write");
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  assert.throws(() => stripTailFile(file, { fsOps: failingFs }), /Simulated ENOSPC mid-write/);
  assert.equal(fs.readFileSync(file, "utf8"), originalRaw);
  assert.deepEqual(
    fs.readdirSync(dir).filter((f) => f.includes(".tmp-")),
    [],
  );
});

test("jsonl_strip_aborts_rename_on_concurrent_modification", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "concurrent.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appendedLine =
    JSON.stringify({
      type: "user",
      uuid: "u3-new",
      parentUuid: "a2-text",
      message: { role: "user", content: "concurrent write!" },
    }) + "\n";

  assert.throws(
    () =>
      stripTailFile(file, {
        beforeRenameHook: () => {
          // 模拟并发 CLI 在 rename 前向同文件追加了新行
          fs.appendFileSync(file, appendedLine, "utf8");
        },
      }),
    (err) => err instanceof StripConcurrentWriteError && err.code === "CONCURRENT_TRANSCRIPT_MODIFICATION",
  );

  // 并发写入的新内容完好保留，未被旧快照覆盖，且 .tmp- 已清理
  const afterRaw = fs.readFileSync(file, "utf8");
  assert.ok(afterRaw.includes("u3-new"));
  assert.deepEqual(
    fs.readdirSync(dir).filter((f) => f.includes(".tmp-")),
    [],
  );
});

test("only the three newest backups of a transcript stay", async (t) => {
  const dir = makeTempDir(t);
  const backupDir = path.join(dir, "baks");
  const file = path.join(dir, "rotate.jsonl");
  const written = [];
  for (let i = 0; i < 5; i++) {
    writeJsonl(file, makeTwoTurnTranscript());
    written.push(path.basename(stripTailFile(file, { backupDir }).backupPath));
    await new Promise((r) => setTimeout(r, 5)); // The name contains the time in milliseconds.
  }
  assert.deepEqual(fs.readdirSync(backupDir).sort(), written.slice(-3));
});

test("jsonl_strip_refused_during_gated_and_active_tool_loop", async (t) => {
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

test("cache guard skips full misses and reads below the cacheable minimum", () => {
  for (const [nextCacheRead, reason] of [
    [0, /full cache miss/],
    [1023, /below min_cacheable_prefix_tokens/],
  ]) {
    const check = verifyPostStripCacheHit({ prevCacheRead: 4114, nextCacheRead });
    assert.equal(check.checked, false);
    assert.equal(check.comparable, false);
    assert.equal(check.degrade, false);
    assert.equal(check.minExpected, 3374);
    assert.match(check.reason, reason);
  }
  const partial = verifyPostStripCacheHit({ prevCacheRead: 4114, nextCacheRead: 1024 });
  assert.equal(partial.comparable, true);
  assert.equal(partial.degrade, true);
  const hit = verifyPostStripCacheHit({ prevCacheWrite: 4114, nextCacheRead: 3374 });
  assert.equal(hit.hit, true);
  assert.equal(hit.degrade, false);
});

test("partial cache loss pauses tail strip for three turns and a second strike disables it", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "cachecheck.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());

  let turnNo = 0;
  const events = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    model: "haiku",
    transcriptPath: file,
    enableThinkingTailStrip: true,
    emitEvent: (ev) => events.push(ev),
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () =>
      (async function* () {
        turnNo++;
        const cacheRead = [2, 6].includes(turnNo) ? 1800 : 4114;
        yield {
          type: "assistant",
          uuid: `a-${turnNo}`,
          session_id: "s-cache",
          message: {
            id: `msg-${turnNo}`,
            role: "assistant",
            model: "claude-haiku-5-5",
            content: [{ type: "text", text: "ok" }],
            usage: { cache_read_input_tokens: cacheRead },
          },
        };
        yield { type: "result", session_id: "s-cache", result: "ok", is_error: false };
      })(),
  });
  t.after(() => session.stop());
  await session.initialize();
  const turn = async () => (await session.sendTurn({ prompt: "next turn" })).completion;
  const guardWarnings = () =>
    events.filter(
      (e) => e.event === "warning" && ["TAIL_STRIP_CACHE_MISS_DEGRADED", "TAIL_STRIP_RESTORED"].includes(e.data.code),
    );
  const assertDisabled = async () => {
    assert.equal(session.capabilities.can_tail_strip_thinking, false);
    assert.equal(session.capabilities.thinking_counts_in_later_input, true);
    await assert.rejects(() => session.stripTail(), { code: "TAIL_STRIP_DISABLED" });
  };

  await turn();
  assert.equal((await session.stripTail()).changed, true);
  const firstMiss = await turn();
  assert.equal(firstMiss.cache_check.comparable, true);
  assert.equal(firstMiss.cache_check.degrade, true);
  assert.deepEqual(firstMiss.tail_strip_guard, { strikes: 1, cooldown_turns_remaining: 3 });
  await assertDisabled();
  for (const remaining of [2, 1, 0]) {
    const summary = await turn();
    assert.equal(summary.cache_check, null);
    assert.deepEqual(summary.tail_strip_guard, { strikes: 1, cooldown_turns_remaining: remaining });
    if (remaining > 0) await assertDisabled();
  }
  assert.equal(session.capabilities.can_tail_strip_thinking, true);
  assert.equal(session.capabilities.thinking_counts_in_later_input, false);
  const restoreIdx = events.findIndex((e) => e.event === "warning" && e.data.code === "TAIL_STRIP_RESTORED");
  assert.equal(events[restoreIdx].state, SessionState.DRAINING, "restore must precede Idle auto-strip");

  // Emulate new thinking written by the third cooldown turn.
  writeJsonl(file, makeTwoTurnTranscript());
  assert.equal((await session.stripTail()).changed, true);
  const secondMiss = await turn();
  assert.equal(secondMiss.cache_check.degrade, true);
  assert.deepEqual(secondMiss.tail_strip_guard, { strikes: 2, cooldown_turns_remaining: 0 });
  for (let i = 0; i < 4; i++) {
    await turn();
    await assertDisabled();
  }
  assert.deepEqual(
    guardWarnings().map((e) => e.data.code),
    ["TAIL_STRIP_CACHE_MISS_DEGRADED", "TAIL_STRIP_RESTORED", "TAIL_STRIP_CACHE_MISS_DEGRADED"],
  );
});

test("a fresh bridge process resumes a session guard snapshot", async (t) => {
  for (const strikes of [1, 2]) {
    const events = [];
    const session = new ClaudeBridgeSession({
      enableThinkingTailStrip: true,
      selfCheckFn: OK_SELFCHECK,
      emitEvent: (ev) => events.push(ev),
      sdkQuery: () =>
        (async function* () {
          yield { type: "result", session_id: "same-session", result: "ok", is_error: false };
        })(),
    });
    t.after(() => session.stop());
    await session.initialize({ session_id: "same-session" });
    const turn = await session.sendTurn({
      prompt: "continue",
      tail_strip_guard: { strikes, cooldown_turns_remaining: strikes === 1 ? 1 : 0 },
    });
    assert.deepEqual((await turn.completion).tail_strip_guard, { strikes, cooldown_turns_remaining: 0 });
    assert.equal(session.capabilities.can_tail_strip_thinking, strikes === 1);
    assert.equal(
      events.some((ev) => ev.data.code === "TAIL_STRIP_RESTORED"),
      strikes === 1,
    );
  }
});

for (const change of ["model", "native_session", "expired", "prefix"])
  test("cache comparison excludes " + change, async (t) => {
    const dir = makeTempDir(t),
      file = path.join(dir, "compare.jsonl");
    writeJsonl(file, makeTwoTurnTranscript());
    let n = 0;
    const warnings = [];
    const session = new ClaudeBridgeSession({
      cwd: dir,
      model: "haiku",
      transcriptPath: file,
      enableThinkingTailStrip: true,
      selfCheckFn: OK_SELFCHECK,
      emitEvent: (e) => {
        if (e.event === "warning") warnings.push(e);
      },
      sdkQuery: () =>
        (async function* () {
          n++;
          yield {
            type: "assistant",
            session_id: change === "native_session" && n === 2 ? "new" : "same",
            uuid: "a" + n,
            message: {
              id: "m" + n,
              model: n === 2 && change === "model" ? "sonnet" : "haiku",
              content: [{ type: "text", text: "ok" }],
              usage: { cache_read_input_tokens: n === 1 ? 10000 : 0 },
            },
          };
          yield {
            type: "result",
            session_id: change === "native_session" && n === 2 ? "new" : "same",
            is_error: false,
            result: "ok",
          };
        })(),
    });
    await session.initialize();
    await (await session.sendTurn({ prompt: "one" })).completion;
    await session.stripTail();
    const now = Date.now;
    try {
      if (change === "expired") Date.now = () => now() + 300000;
      const sum = await (
        await session.sendTurn({ prompt: "two", ...(change === "prefix" ? { system_prompt: "new prefix" } : {}) })
      ).completion;
      assert.equal(sum.cache_check.comparable, false);
      assert.equal(sum.cache_check.degrade, false);
      assert.equal(session.capabilities.can_tail_strip_thinking, true);
      assert(!warnings.some((w) => w.data.code === "TAIL_STRIP_CACHE_MISS_DEGRADED"));
    } finally {
      Date.now = now;
      await session.stop();
    }
  });

test("jsonl_strip_concurrent_lockfile_blocks_parallel_strip", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "locked.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".locked.jsonl.strip.lock");
  fs.writeFileSync(lockFile, JSON.stringify({ pid: process.pid, ts: Date.now() }), "utf8");

  assert.throws(
    () => stripTailFile(file),
    (err) => err instanceof StripConcurrentWriteError && err.code === "CONCURRENT_TRANSCRIPT_MODIFICATION",
  );
  fs.unlinkSync(lockFile);
});

test("jsonl_strip_reclaims_only_a_confirmed_dead_holder_under_an_exclusive_guard", (t) => {
  const dir = makeTempDir(t);
  const child = spawnSync(process.execPath, ["-e", ""]);
  assert.equal(child.status, 0);
  const file = path.join(dir, "stale.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".stale.jsonl.strip.lock");
  const guard = `${lockFile}.reclaim`;
  const stale = JSON.stringify({ pid: child.pid, ts: Date.now() });
  fs.writeFileSync(lockFile, stale);
  fs.mkdirSync(guard);
  assert.throws(() => stripTailFile(file), StripConcurrentWriteError);
  assert.equal(fs.readFileSync(lockFile, "utf8"), stale);
  assert.ok(fs.existsSync(guard));
  fs.rmdirSync(guard);

  // A stale observation must not authorize deleting a replacement claim.
  const current = JSON.stringify({ pid: process.pid, ts: Date.now(), id: "current" });
  fs.writeFileSync(lockFile, current);
  let reads = 0;
  const staleView = {
    ...fs,
    readFileSync(p, ...args) {
      if (p === lockFile && ++reads === 1) return stale;
      return fs.readFileSync(p, ...args);
    },
  };
  assert.throws(() => stripTailFile(file, { fsOps: staleView }), StripConcurrentWriteError);
  assert.equal(fs.readFileSync(lockFile, "utf8"), current);
  assert.equal(fs.existsSync(guard), false);

  fs.writeFileSync(lockFile, stale);
  let inspected = false;
  const fsOps = {
    ...fs,
    readFileSync(p, ...args) {
      if (p === lockFile) {
        assert.ok(fs.existsSync(guard));
        inspected = true;
      }
      return fs.readFileSync(p, ...args);
    },
  };
  assert.equal(stripTailFile(file, { fsOps }).changed, true);
  assert.ok(inspected);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);
});

test("jsonl_strip_age_never_authorizes_removing_a_live_or_partial_lock", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "old.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const before = fs.readFileSync(file, "utf8");
  const lockFile = path.join(dir, ".old.jsonl.strip.lock");
  const old = new Date(Date.now() - 10 * 60 * 1000);
  for (const raw of [JSON.stringify({ pid: process.pid, ts: old.getTime() }), "", '{"pid":', "{}"]) {
    fs.writeFileSync(lockFile, raw);
    fs.utimesSync(lockFile, old, old);
    assert.throws(() => stripTailFile(file), StripConcurrentWriteError);
    assert.equal(fs.readFileSync(lockFile, "utf8"), raw);
    assert.equal(fs.readFileSync(file, "utf8"), before);
    assert.equal(fs.existsSync(`${lockFile}.reclaim`), false);
  }
});

test("jsonl_strip_abandons_only_its_own_lock_on_metadata_write_failure", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "metadata.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const fsOps = {
    ...fs,
    writeFileSync() {
      throw new Error("simulated metadata error");
    },
  };
  assert.throws(() => stripTailFile(file, { fsOps }), StripConcurrentWriteError);
  assert.equal(fs.existsSync(path.join(dir, ".metadata.jsonl.strip.lock")), false);
  assert.equal(stripTailFile(file).changed, true);
});

test("jsonl_strip_concurrent_append_during_verify_skips_restore_and_preserves_backup", async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "verify-append.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appended =
    JSON.stringify({
      type: "user",
      uuid: "u-appended",
      parentUuid: "a2-text",
      message: { role: "user", content: "new msg" },
    }) + "\n";

  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    enableThinkingTailStrip: true,
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    selfCheckFn: OK_SELFCHECK,
    stripTailFn: (transcript, options) =>
      stripTailFile(transcript, {
        ...options,
        verifyHook: () => {
          // Another process adds a message after the rename, and the verification fails.
          fs.appendFileSync(file, appended, "utf8");
          throw new Error("Injected verify failure after concurrent append");
        },
      }),
  });
  await session.initialize();

  let caughtErr;
  try {
    await session.stripTail();
  } catch (err) {
    caughtErr = err;
  }

  assert.ok(caughtErr instanceof StripVerificationError);
  assert.equal(caughtErr.details.restored, false);
  assert.equal(caughtErr.details.skippedRestoreDueToConcurrentAppend, true);
  assert.ok(fs.existsSync(caughtErr.details.backupPath));
  // 绝不能用旧备份覆盖外部新追加的数据
  assert.ok(fs.readFileSync(file, "utf8").includes("u-appended"));
  assert.ok(warnings.some((w) => w.data.code === "TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND"));
  await session.stop();
});

test("jsonl_strip_write_error_with_concurrent_append_preserves_disk_and_backup", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "rename-err-append.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const appended =
    JSON.stringify({
      type: "user",
      uuid: "u-race",
      parentUuid: "a2-text",
      message: { role: "user", content: "race" },
    }) + "\n";

  const raceFs = {
    ...fs,
    renameSync(src, dst) {
      if (String(src).includes(".tmp-")) {
        fs.appendFileSync(dst, appended, "utf8");
        throw new Error("Simulated rename failure during concurrent append");
      }
      return fs.renameSync(src, dst);
    },
  };

  assert.throws(
    () => stripTailFile(file, { fsOps: raceFs }),
    (err) => err instanceof StripConcurrentWriteError && err.details.skippedRestoreDueToConcurrentAppend === true,
  );
  assert.ok(fs.readFileSync(file, "utf8").includes("u-race"));
  assert.ok(
    fs.existsSync(
      fs
        .readdirSync(dir)
        .map((f) => path.join(dir, f))
        .find((f) => f.includes(".bak-")),
    ),
  );
});

test("jsonl_strip_reclaims_stale_zero_byte_lock_and_abandoned_reclaim_guard", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "stale-empty.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".stale-empty.jsonl.strip.lock");
  const guard = `${lockFile}.reclaim`;

  // 1) Stale 0-byte .strip.lock older than staleLockMs (e.g., 45m) is safely reclaimed.
  const ancient = new Date(Date.now() - 45 * 60 * 1000);
  fs.writeFileSync(lockFile, "");
  fs.utimesSync(lockFile, ancient, ancient);
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);

  // 2) Abandoned .reclaim dir with a dead owner.json is reclaimed immediately even for a dead lock.
  writeJsonl(file, makeTwoTurnTranscript());
  const child = spawnSync(process.execPath, ["-e", ""]);
  assert.equal(child.status, 0);
  fs.writeFileSync(lockFile, JSON.stringify({ pid: child.pid, ts: Date.now() }));
  fs.mkdirSync(guard);
  fs.writeFileSync(path.join(guard, "owner.json"), JSON.stringify({ pid: child.pid, ts: Date.now() }));
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);

  // 3) Ownerless .reclaim dir older than staleLockMs is reclaimed too.
  writeJsonl(file, makeTwoTurnTranscript());
  fs.writeFileSync(lockFile, JSON.stringify({ pid: child.pid, ts: Date.now() }));
  fs.mkdirSync(guard);
  fs.utimesSync(guard, ancient, ancient);
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);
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
