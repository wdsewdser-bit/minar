import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { cacheKeepaliveText, latestCacheKeepaliveText } from "../../src/features/usage/cacheKeepalive.ts";
import { runEvent } from "../helpers/events.ts";
import { visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const probe = (data: Record<string, unknown>) => ({ type: "cache.keepalive", data: { status: "succeeded", ...data } });

const usage = (read: number, write: number) => ({
  cache_read_tokens: read,
  cache_write_tokens: write,
  cache_write_known: true,
});

const WARM_CACHE = { status: "warm", remainingMs: 1000, detailLabel: "00:01", shortLabel: "00:01", tone: "ok" };

const { load } = await ssrServer();

const { QuotaDetails } = await load("/src/features/usage/QuotaDetails.tsx");

test("cache keeper status counts attempts, with the next schedule and reason", () => {
  assert.match(
    cacheKeepaliveText({
      count: 2,
      max_idle_keepalives: 3,
      next_at_ms: 1700000000000,
      ttl_secs: 300,
      ttl_source: "model",
    }),
    /Requests to keep the cache warm: 2 of 3.*.* · active, next one: .*.*set for the model/,
  );
  assert.match(
    cacheKeepaliveText({ count: 3, max_idle_keepalives: 3, reason: "idle_limit" }),
    /stopped: the limit of requests is reached/,
  );
  assert.match(
    cacheKeepaliveText({ count: 4, max_idle_keepalives: 3, background_active: true }),
    / \(no limit while a background job runs\)/,
  );
});

test("default is one for main/child and metering caveats stay visible", () => {
  assert.match(cacheKeepaliveText({ count: 0 }), /Requests to keep the cache warm: 0 of 1/);
  assert.match(cacheKeepaliveText({ count: 0, reason: "AGY 无历史续期未验证，已停用保活" }), /AGY.*已停用保活/);
  assert.match(cacheKeepaliveText({ ttl_secs: 3600, cache_metrics_note: "cache_write 未提供" }), /cache_write 未提供/);
});

test("latest main probe distinguishes measured warm, partial, cold writes and unknown", () => {
  const warm = probe({ hit: true, cache_outcome: "warm_read", usage: usage(100_000, 0) });
  const partial = probe({ hit: true, cache_outcome: "partial_read", usage: usage(100, 99_900) });
  const cold = probe({ hit: false, cache_outcome: "cold_write", usage: usage(0, 100_000) });
  const unknown = probe({ hit: false, cache_outcome: "unknown", usage: null });
  const failed = probe({ status: "failed", hit: true, cache_outcome: "unknown", usage: usage(100_000, 0) });
  assert.match(
    latestCacheKeepaliveText([warm])!,
    /Last request to keep the cache warm: 100,000 tokens read from the cache/,
  );
  assert.match(
    latestCacheKeepaliveText([warm, partial])!,
    /Last request to keep the cache warm: 100 tokens read from the cache, 99,900 written/,
  );
  assert.match(
    latestCacheKeepaliveText([warm, cold])!,
    /Last request to keep the cache warm: nothing read, 100,000 tokens written/,
  );
  assert.match(
    latestCacheKeepaliveText([warm, unknown])!,
    /Last request to keep the cache warm: no result that can be checked/,
  );
  assert.match(
    latestCacheKeepaliveText([warm, failed])!,
    /The last request to keep the cache warm failed\. The state of the cache is unknown\./,
  );
});

test("old flags are not reclassified and child probes do not label the parent", () => {
  const warm = probe({ hit: true, cache_outcome: "warm_read", usage: usage(123, 0) });
  assert.equal(latestCacheKeepaliveText([warm, probe({ hit: true })]), null);
  assert.equal(latestCacheKeepaliveText([warm, probe({ hit: false, status: "failed" })]), null);
  assert.equal(latestCacheKeepaliveText([warm, probe({ cache_outcome: "some_future_value" })]), null);
  const child = probe({ child_session_id: "child", cache_outcome: "cold_write", usage: usage(0, 100_000) });
  assert.match(
    latestCacheKeepaliveText([warm, child])!,
    /Last request to keep the cache warm: 123 tokens read from the cache/,
  );
  assert.equal(latestCacheKeepaliveText([child]), null);
});

test("a running turn and a missing baseline are explained", () => {
  assert.equal(
    cacheKeepaliveText({ reason: "turn_running", ttl_secs: 300 }),
    "A turn is running, its requests keep the cache warm · TTL 300s",
  );
  assert.match(
    cacheKeepaliveText({ reason: "awaiting_baseline" }, { turnRunning: true }),
    /A turn is running, its requests keep the cache warm/,
  );
  const idle = cacheKeepaliveText({ reason: "awaiting_baseline", count: 0 });
  assert.doesNotMatch(idle, /Stopped/);
  assert.match(
    idle,
    /Keeping warm has not started: no real request has finished since the server started\. It begins after the next one/,
  );
});

test("the state that was observed is shown, not the old switch", () => {
  const cacheEvents = [
    runEvent(1, "cache.keepalive", {
      hit: true,
      status: "succeeded",
      cache_outcome: "partial_read",
      usage: { cache_read_tokens: 100, cache_write_tokens: 99_900, cache_write_known: true },
    }),
  ];
  const props = { order: [], buckets: {}, cacheState: WARM_CACHE, connection: "connected", cacheEvents };
  const idle = visibleText(renderToString(() => QuotaDetails(props)));
  assert.match(idle, /Last request to keep the cache warm: 100 tokens read from the cache, 99,900 written/);
  const running = visibleText(renderToString(() => QuotaDetails({ ...props, turnRunning: true })));
  assert.doesNotMatch(running, /Last request to keep the cache warm: result unknown/);
});
