// After a strip the next request has to hit the prompt cache still. The guard compares the reads and stops strips that
// cost more than they save.

import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";
import { verifyPostStripCacheHit } from "../tail-strip/verify.mjs";
import { makeTempDir, makeTwoTurnTranscript, OK_SELFCHECK, writeJsonl } from "./strip-fixture.mjs";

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

for (const { switchModel, cacheRead } of [
  { switchModel: false, cacheRead: 0 },
  { switchModel: true, cacheRead: 0 },
  { switchModel: true, cacheRead: 1800 },
])
  test(`a cache read of ${cacheRead} after 4114 does not count when the first request ${switchModel ? "switches" : "keeps"} the model`, async () => {
    const haiku = "claude-haiku-5-5";
    const sonnet = "claude-sonnet-5-5";
    const sessionId = "same-native-session";
    let n = 0;
    const events = [];
    const session = new ClaudeBridgeSession({
      cwd: process.cwd(),
      model: haiku,
      transcriptPath: "in-memory-only",
      enableThinkingTailStrip: true,
      selfCheckFn: OK_SELFCHECK,
      emitEvent: (e) => events.push(e),
      stripTailFn: () => ({ changed: true, strippedBlocks: 1, droppedEntries: 0 }),
      sdkQuery: () =>
        (async function* () {
          n++;
          // The baseline must use the pre-strip last request, not the first one.
          const first = {
            id: "first-" + n,
            model: n === 1 || switchModel ? sonnet : haiku,
            usage: { cache_read_input_tokens: n === 1 ? 3490 : cacheRead },
          };
          const followUp = { id: "last-" + n, model: haiku, usage: { cache_read_input_tokens: 4114 } };
          const start = (message) => ({
            type: "stream_event",
            session_id: sessionId,
            event: { type: "message_start", message },
          });
          const assistant = (message) => ({
            type: "assistant",
            session_id: sessionId,
            uuid: message.id,
            message: { ...message, content: [{ type: "text", text: "ok" }] },
          });
          if (n === 2) yield { ...start(followUp), parent_tool_use_id: "subagent-tool" };
          yield start(first);
          yield assistant(first);
          // A later tool-loop request reports Haiku, hiding the first request's actual model in the old path.
          yield start(followUp);
          yield assistant(followUp);
          yield { type: "result", session_id: sessionId, is_error: false, result: "ok" };
        })(),
    });
    try {
      await session.initialize();
      await (await session.sendTurn({ prompt: "one" })).completion;
      await session.stripTail();
      const summary = await (await session.sendTurn({ prompt: "two", model: haiku })).completion;
      assert.equal(summary.model, haiku);
      assert.equal(summary.cache_check.baseline, 4114);
      assert.equal(summary.cache_check.nextCacheRead, cacheRead);
      assert.equal(summary.cache_check.checked, false);
      assert.equal(summary.cache_check.comparable, false);
      assert.equal(summary.cache_check.degrade, false);
      assert.match(summary.cache_check.reason, switchModel ? /model changed/ : /full cache miss/);
      assert.equal(session.capabilities.can_tail_strip_thinking, true);
      assert.equal(
        events.some((e) => e.event === "warning" && e.data.code === "TAIL_STRIP_CACHE_MISS_DEGRADED"),
        false,
      );
    } finally {
      await session.stop();
    }
  });
