import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { nextEvent, restartEvents } from "../helpers/events.ts";
import { htmlOf, visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, setFoldOpen } = await ssrServer();

const { Thinking } = await load("/src/features/timeline/Thinking.tsx");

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
    htmlOf(() => Thinking({ tokens: 37, model: "haiku" })),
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
  setFoldOpen("think:titles", true);
  const html = htmlOf(() =>
    Thinking({ foldId: "think:titles", reasoning: "**正在检查工作区****我先检查工作区****Removing key**" }),
  );
  assert(!html.includes("**"), "raw bold markers must not reach the page");
  assert.deepEqual(
    [...html.matchAll(/<strong[^>]*class="thinking-h"[^>]*>([^<]*)<\/strong>/g)].map((m) => m[1]),
    ["正在检查工作区", "我先检查工作区", "Removing key"],
  );
  assert.match(html, /class="s">正在检查工作区</);
});

test("the newest thinking of a running turn stands outside the group of tools", () => {
  restartEvents();
  const events = [
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "a" }),
    nextEvent("tool.state", { call_id: "t1", name: "run_code", state: "completed" }),
    nextEvent("tool.state", { call_id: "t2", name: "run_code", state: "completed" }),
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "newest" }),
  ];
  assert.deepEqual(
    turnFlow(events).map((s) => s.kind),
    ["group"],
  );
  const live = turnFlow(events, { liveTail: true });
  assert.deepEqual(
    live.map((s) => s.kind),
    ["group", "reasoning"],
  );
  assert.equal((live[1] as { text: string }).text, "newest");
  const html = htmlOf(() => Thinking({ reasoning: "新的思考内容", live: true }));
  assert.doesNotMatch(html, / 字</); // 进行中没有真实 token 时不显示字数 / No char count while running
});

test("missing thinking is explained, and no thinking shows nothing", () => {
  assert.equal(
    visibleText(renderToString(() => Thinking({ status: "not_thought", tokens: 0, model: "claude-haiku-5-5" }))).trim(),
    "",
  );
  assert.match(
    visibleText(renderToString(() => Thinking({ status: "text_unavailable", tokens: 64 }))),
    /已思考 64 tokens，供应商没有返回思考文本/,
  );
  assert.match(visibleText(renderToString(() => Thinking({ model: "haiku" }))), /未返回思考正文/);
});
