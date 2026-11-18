import test, { after } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "vite";
import solid from "vite-plugin-solid";
import { renderToString } from "solid-js/web";
import { formatTurnUsage, turnUsageByRun } from "../src/turnCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import type { DurableEvent } from "../src/types.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true, include: [] },
  appType: "custom",
});
after(() => vite.close());
const { MessageList } = await vite.ssrLoadModule("/src/Messages.tsx");

const visible = (html: string) => html.replace(/<!--.*?-->/g, "").replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");
const evt = (seq: number, type: string, data: Record<string, unknown>, run_id?: string): DurableEvent => ({
  event_id: `e${seq}`,
  stream_id: "s1",
  seq: String(seq),
  gseq: String(seq),
  type,
  event_version: 1,
  at_ms: 1700000000000 + seq,
  run_id,
  data,
});

test("formatTurnUsage matches prompt format and detects cache invalidation", () => {
  const normal = formatTurnUsage({
    input_tokens: 12300,
    uncached_input_tokens: 46,
    output_tokens: 800,
    cache_read_tokens: 11054,
    cache_write_tokens: 1200,
    cache_hit_rate: 0.8987,
  });
  assert.equal(normal.text, "输入 12.3k · 缓存读 90% · 写 1.2k · 输出 800");
  assert.equal(normal.cacheInvalidated, false);

  const invalidated = formatTurnUsage({
    input_tokens: 12300,
    uncached_input_tokens: 300,
    output_tokens: 500,
    cache_read_tokens: 0,
    cache_write_tokens: 12000,
    cache_hit_rate: 0,
  });
  assert.equal(invalidated.text, "输入 12.3k · 缓存读 0% · 写 12k · 输出 500");
  assert.equal(invalidated.cacheInvalidated, true);

  const unknownWrite = formatTurnUsage({
    input_tokens: 5000,
    uncached_input_tokens: 1000,
    output_tokens: 400,
    cache_read_tokens: 4000,
    cache_write_tokens: null,
    cache_hit_rate: 0.8,
  });
  assert.equal(unknownWrite.text, "输入 5k · 缓存读 80% · 输出 400");
  assert.equal(unknownWrite.cacheInvalidated, false);
});

test("MessageList renders per-turn usage footer, highlights cache invalidation, and ignores cache.keepalive", () => {
  let state = reduceState(createInitialState(), { type: "session.select", sessionId: "s1" });
  const events: DurableEvent[] = [
    evt(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "hi" }),
    evt(2, "run.started", { input_ids: ["i1"], run_id: "r1" }, "r1"),
    evt(3, "message.part", { message_id: "m1", step_id: "st1", kind: "text", text: "ok" }, "r1"),
    evt(4, "message.finalized", { message_id: "m1", role: "assistant", text: "ok", complete: true }, "r1"),
    evt(5, "run.finished", {
      run_id: "r1",
      status: "succeeded",
      reason: "succeeded",
      pending_input_ids: [],
      usage: {
        input_tokens: 12300,
        uncached_input_tokens: 300,
        output_tokens: 420,
        cache_read_tokens: 0,
        cache_write_tokens: 12000,
        cache_hit_rate: 0,
      },
    }, "r1"),
    // Keepalive event must not enter messages or render a usage line
    evt(6, "cache.keepalive", {
      request_key: "ka1",
      provider: "claude-bridge",
      model: "claude-haiku-5-5",
      status: "succeeded",
      usage: { input_tokens: 10, output_tokens: 1, cache_read_tokens: 10000, cache_write_tokens: 0, cache_write_known: true },
    }),
  ];
  for (const e of events) state = reduceState(state, { type: "event.received", event: e });
  const session = state.sessions.s1;
  assert.equal(session.messages.length, 2);
  assert.equal(turnUsageByRun(session.events).size, 1);

  const render = (view: typeof session) => renderToString(() => MessageList({
    session: view,
    live: [],
    noProvider: false,
    waiting: null,
    unsupported: () => false,
    onConfigure: () => {},
    onPin: () => {},
    onRevert: () => {},
    onLoadFull: () => {},
    onSkipPrefetch: async () => {},
    onFeedback: () => {},
  })).replace(/<!--.*?-->/g, "");
  const html = render(session);

  assert.equal(html.match(/class="turn-usage/g)?.length, 1);
  assert.match(html, /class="turn-usage is-cache-miss"/);
  assert.match(html, /<span class="ac-text">缓存读 0% · 写 12k<\/span>/);
  assert.match(visible(html), /输入 12.3k · 缓存读 0% · 写 12k · 输出 420/);
  assert(!html.includes("ka1"));

  const withoutAssistant = render({ ...session, messages: session.messages.filter((m) => m.role === "user") });
  assert.equal(withoutAssistant.match(/class="turn-usage/g)?.length, 1);
  assert.match(visible(withoutAssistant), /输入 12.3k · 缓存读 0% · 写 12k · 输出 420/);

  const keepaliveOnly = render({ ...session, messages: [], events: events.filter((e) => e.type === "cache.keepalive") });
  assert.doesNotMatch(keepaliveOnly, /turn-usage|ka1/);
});
