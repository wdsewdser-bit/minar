import assert from "node:assert/strict";
import { test } from "node:test";
import { type ResolvePromptCacheInput, resolvePromptCacheState } from "../../src/features/usage/promptCache.ts";

const NOW = 1_766_000_600_000;
const HOUR = 3_600_000;
const event = (type: string, secondsAgo: number, run_id = "r1") => ({ type, run_id, at_ms: NOW - secondsAgo * 1000 });

/** Status, seconds left, and both texts. */
function shown(input: Partial<ResolvePromptCacheInput>) {
  const { status, remainingMs, detailLabel, shortLabel } = resolvePromptCacheState({
    turnRunning: false,
    serverRemainingMs: null,
    nowMs: NOW,
    ...input,
  });
  return [status, remainingMs === null ? null : remainingMs / 1000, detailLabel, shortLabel];
}
const UNKNOWN = ["unknown", null, "Not available: the cache has not been used yet", "—"];
const EXPIRED = ["expired", 0, "Cache expired", "expired"];
const IN_USE = ["active_turn", null, "Kept warm by the turn", "in use"];

test("the longest time that a source knows counts, and the countdown runs since the answer", () => {
  assert.deepEqual(shown({}), UNKNOWN);
  assert.deepEqual(shown({ serverRemainingMs: 90_000 }), ["warm", 90, "01:30", "01:30"]);
  assert.deepEqual(shown({ serverRemainingMs: 90_000, observedAtMs: NOW - 30_000 })[1], 60);
  assert.deepEqual(shown({ serverRemainingMs: 90_000, serverExpiresAtMs: NOW + 120_000 })[1], 120);
  assert.deepEqual(shown({ serverRemainingMs: 90_000, cacheKeepalive: { remaining_ms: 100_000 } })[1], 100);
  assert.deepEqual(shown({ serverRemainingMs: 0 }), EXPIRED);
  assert.deepEqual(shown({ serverCacheStatus: "expired" }), EXPIRED);
});

test("the last request plus the TTL gives the end of the cache", () => {
  const events = [event("usage.recorded", 100), event("message.part", 50), event("run.finished", 40)];
  assert.equal(shown({ events })[1], 200, "five minutes when nobody knows the TTL");
  assert.equal(shown({ events, fallbackTtlSecs: 3600 })[1], 3500);
  assert.equal(shown({ events, fallbackTtlSecs: 3600, serverTtlMs: 600_000 })[1], 500);
  assert.equal(shown({ events, serverTtlMs: 600_000, cacheKeepalive: { ttl_secs: 1200 } })[1], 1100);
  assert.deepEqual(shown({ serverRemainingMs: 0, serverLastActivityMs: NOW - 600_000, serverTtlMs: 300_000 }), EXPIRED);
});

test("the cache is in use while a turn runs, whatever an older answer says", () => {
  const stale = { turnRunning: true, serverRemainingMs: 0, activeRunId: "r1" };
  assert.deepEqual(shown(stale), IN_USE);
  assert.deepEqual(shown({ ...stale, events: [event("context.usage", 15)], serverTtlMs: HOUR }), [
    "active_turn",
    3585,
    "59:45 · kept warm by the turn",
    "59:45",
  ]);
  for (const said of [
    { serverCacheStatus: "active_turn" },
    { cacheKeepalive: { reason: "turn_running" } },
    { cacheKeepalive: { turn_running: true } },
  ])
    assert.deepEqual(shown({ serverRemainingMs: 0, ...said }), IN_USE);
});

test("a running turn keeps the cache with its own steps, its tools and its text", () => {
  const running = { turnRunning: true, activeRunId: "r1" };
  const events = [event("usage.recorded", 100), event("tool.state", 20), event("usage.recorded", 10, "r0")];
  assert.equal(shown({ ...running, events })[1], 280, "a request of another run does not count");
  assert.equal(shown({ ...running, events, activeStreamLastDeltaAtMs: NOW - 3000 })[1], 297);
  assert.equal(shown({ activeRunId: "r1", events, activeStreamLastDeltaAtMs: NOW - 3000 })[1], 290);
});

test("nothing left does not mean expired without a TTL, or when the server does not know the cache", () => {
  const noTtl = ["unknown", null, "Not available: the cache has no TTL", "—"];
  assert.deepEqual(shown({ serverRemainingMs: 0, serverTtlMs: 0 }), noTtl);
  assert.deepEqual(shown({ serverRemainingMs: 0, cacheKeepalive: { ttl_secs: 0, cache_status: "unknown" } }), noTtl);
  assert.deepEqual(shown({ serverRemainingMs: 0, serverCacheStatus: "unknown" }), UNKNOWN);
  assert.equal(shown({ serverRemainingMs: 5000, serverCacheStatus: "unknown" })[0], "warm");
});
