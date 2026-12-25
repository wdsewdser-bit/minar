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
    /已尝试保活 2\/3 次.*保活中，下次.*模型覆盖/,
  );
  assert.match(cacheKeepaliveText({ count: 3, max_idle_keepalives: 3, reason: "idle_limit" }), /已停止：已达次数上限/);
  assert.match(
    cacheKeepaliveText({ count: 4, max_idle_keepalives: 3, background_active: true }),
    /后台任务期间不限次数/,
  );
});

test("default is one for main/child and metering caveats stay visible", () => {
  assert.match(cacheKeepaliveText({ count: 0 }), /已尝试保活 0\/1 次/);
  assert.match(cacheKeepaliveText({ count: 0, reason: "AGY 无历史续期未验证，已停用保活" }), /AGY.*已停用保活/);
  assert.match(cacheKeepaliveText({ ttl_secs: 3600, cache_metrics_note: "cache_write 未提供" }), /cache_write 未提供/);
});

test("latest main probe distinguishes measured warm, partial, cold writes and unknown", () => {
  const warm = probe({ hit: true, cache_outcome: "warm_read", usage: usage(100_000, 0) });
  const partial = probe({ hit: true, cache_outcome: "partial_read", usage: usage(100, 99_900) });
  const cold = probe({ hit: false, cache_outcome: "cold_write", usage: usage(0, 100_000) });
  const unknown = probe({ hit: false, cache_outcome: "unknown", usage: null });
  const failed = probe({ status: "failed", hit: true, cache_outcome: "unknown", usage: usage(100_000, 0) });
  assert.match(latestCacheKeepaliveText([warm])!, /读取了 100,000 缓存 token/);
  assert.match(latestCacheKeepaliveText([warm, partial])!, /读取 100，另写入 99,900 缓存 token/);
  assert.match(latestCacheKeepaliveText([warm, cold])!, /未读到缓存，写入 100,000 token/);
  assert.match(latestCacheKeepaliveText([warm, unknown])!, /未取得可验证的缓存结果/);
  assert.match(latestCacheKeepaliveText([warm, failed])!, /探测失败，缓存结果未知/);
});

test("old flags are not reclassified and child probes do not label the parent", () => {
  const warm = probe({ hit: true, cache_outcome: "warm_read", usage: usage(123, 0) });
  assert.equal(latestCacheKeepaliveText([warm, probe({ hit: true })]), null);
  assert.equal(latestCacheKeepaliveText([warm, probe({ hit: false, status: "failed" })]), null);
  assert.equal(latestCacheKeepaliveText([warm, probe({ cache_outcome: "some_future_value" })]), null);
  const child = probe({ child_session_id: "child", cache_outcome: "cold_write", usage: usage(0, 100_000) });
  assert.match(latestCacheKeepaliveText([warm, child])!, /读取了 123 缓存 token/);
  assert.equal(latestCacheKeepaliveText([child]), null);
});

test("a running turn and a missing baseline are explained", () => {
  assert.equal(
    cacheKeepaliveText({ reason: "turn_running", ttl_secs: 300 }),
    "回合进行中，缓存由真实请求维持 · TTL 300s",
  );
  assert.match(
    cacheKeepaliveText({ reason: "awaiting_baseline" }, { turnRunning: true }),
    /回合进行中，缓存由真实请求维持/,
  );
  const idle = cacheKeepaliveText({ reason: "awaiting_baseline", count: 0 });
  assert.doesNotMatch(idle, /已停止/);
  assert.match(idle, /服务重启后/);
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
  assert.match(idle, /读取 100，另写入 99,900 缓存 token/);
  const running = visibleText(renderToString(() => QuotaDetails({ ...props, turnRunning: true })));
  assert.doesNotMatch(running, /最近保活/);
});
