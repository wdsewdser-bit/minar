import assert from "node:assert/strict";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { Thinking } = await vite.ssrLoadModule("/src/Thinking.tsx");
test("real Thinking component renders public summaries safely; live and finalized both collapse to one line", () => {
  // 改版后思考默认折叠成一行，流式时摘要显示“进行中”和最新一行 / Thinking collapses by default; live shows progress in the summary.
  const html = renderToString(() => Thinking({ reasoning: "public <script> summary", live: true }));
  assert.match(html, /<details/);
  assert(!/<details[^>]*\sopen/.test(html));
  assert.match(html, /class="k">思考</);
  assert.match(html, /进行中/);
  assert.match(html, /&lt;script/);
  assert(!html.includes("<script>"));
  const finished = renderToString(() => Thinking({ reasoning: "public summary" }));
  assert.match(finished, /<details[^>]*>/);
  assert(!/<details[^>]*open/.test(finished));
});
test("real Thinking fallback renders counts without inventing text, and recognizes aliases/backend", () => {
  assert.match(
    renderToString(() => Thinking({ tokens: 37, model: "haiku" })).replace(/<!--.*?-->/g, ""),
    /已思考 37 tokens/,
  );
  for (const props of [
    { model: "haiku" },
    { model: "sonnet" },
    { model: "opus" },
    { model: "claude-haiku-5-5" },
    { backend: "claude-bridge" },
  ])
    assert.match(
      renderToString(() => Thinking(props)),
      /未返回思考正文/,
    );
  assert(!renderToString(() => Thinking({ model: "custom-other" })).includes("未返回思考"));
});
test("count and backend survive real message-finalized event reduction", () => {
  const event = {
    event_id: "e",
    stream_id: "s",
    seq: "1",
    gseq: "1",
    type: "message.finalized",
    event_version: 1,
    at_ms: 1,
    data: { message_id: "m", role: "assistant", text: "answer", raw_thinking_tokens: 37, backend: "claude-bridge" },
  };
  const state = reduceState(createInitialState(), { type: "event.received", event });
  assert.equal(state.sessions.s.messages[0].rawThinkingTokens, 37);
  assert.equal(state.sessions.s.messages[0].backend, "claude-bridge");
});
test("expanded Thinking renders each glued summary title as its own bold heading", () => {
  const html = renderToString(() =>
    Thinking({ reasoning: "**正在检查工作区****我先检查工作区****Removing key**" }),
  ).replace(/<!--.*?-->/g, "");
  assert(!html.includes("**"), "raw bold markers must not reach the page");
  assert.deepEqual(
    [...html.matchAll(/<strong[^>]*class="thinking-h"[^>]*>([^<]*)<\/strong>/g)].map((m) => m[1]),
    ["正在检查工作区", "我先检查工作区", "Removing key"],
  );
  assert.match(html, /class="s">正在检查工作区</);
});
