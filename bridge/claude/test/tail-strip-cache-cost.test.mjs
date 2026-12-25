// COST-1b investigation only. No filesystem writes, network, SDK loading or real transcript access.

import assert from "node:assert/strict";
import crypto from "node:crypto";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { stripTailFromEntries } from "../tail-strip/plan.mjs";

const entry = (type, uuid, parentUuid, content) => ({ type, uuid, parentUuid, message: { role: type, content } });
function fixture() {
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
// Logical messages projection only, NOT a claim about proprietary CLI HTTP serialization.
const bytes = (entries) => Buffer.from(JSON.stringify(entries.map((e) => e.message)));
const sha = (b) => crypto.createHash("sha256").update(b).digest("hex");

test("COST-1b: stripping alters messages already included in an earlier tool-loop input", () => {
  const before = fixture(),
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
  let firstDiff = 0;
  while (knownPriorInput[firstDiff] === priorAfter[firstDiff]) firstDiff++;
  console.log(
    JSON.stringify({
      logical_prior_input_bytes_before: knownPriorInput.length,
      logical_prior_input_bytes_after: priorAfter.length,
      firstDiff,
      sha256_before: sha(knownPriorInput),
      sha256_after: sha(priorAfter),
    }),
  );
});

test("COST-1b: appending a real user before planning freezes the previous turn", () => {
  const before = fixture();
  before.push(entry("user", "next-user", "final", "next turn"));
  const plan = stripTailFromEntries(before);
  assert.equal(plan.changed, false);
  assert.deepEqual(bytes(plan.entries), bytes(before));
});

const selfCheckFn = async () => ({
  sdk: { available: true, resume_session_at_supported: true },
  cli: { available: false },
  rewind_available: true,
  preferred_transport: "sdk",
  can_tail_strip_thinking: true,
  warnings: [],
});
for (const { switchModel, cacheRead } of [
  { switchModel: false, cacheRead: 0 },
  { switchModel: true, cacheRead: 0 },
  { switchModel: true, cacheRead: 1800 },
])
  test(`COST-1b: 4114 -> ${cacheRead}, first request ${switchModel ? "switches models" : "stays on Haiku"}`, async () => {
    const haiku = "claude-haiku-5-5";
    const sonnet = "claude-sonnet-5-5";
    const sessionId = "same-native-session";
    let n = 0;
    const events = [];
    const session = new ClaudeBridgeSession({
      cwd: process.cwd(),
      model: haiku,
      transcriptPath: "COST1B-IN-MEMORY-ONLY",
      enableThinkingTailStrip: true,
      selfCheckFn,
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
