import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { nextEvent, restartEvents } from "../helpers/events.ts";
import { htmlOf, visibleText } from "../helpers/html.ts";
import { sessionHtml } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, setFoldOpen } = await ssrServer();

const { Thinking } = await load("/src/features/timeline/Thinking.tsx");
const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("real Thinking component renders public summaries safely; live and finalized both collapse to one line", () => {
  // Thinking collapses by default; live shows progress in the summary.
  const html = renderToString(() => Thinking({ reasoning: "public <script> summary", live: true }));
  assert.match(html, /<details/);
  assert(!/<details[^>]*\sopen/.test(html));
  assert.match(html, /class="k">Thoughts</);
  assert.match(html, /in progress/);
  assert.match(html, /&lt;script/);
  assert(!html.includes("<script>"));
  const finished = renderToString(() => Thinking({ reasoning: "public summary" }));
  assert.match(finished, /<details[^>]*>/);
  assert(!/<details[^>]*open/.test(finished));
});

test("real Thinking fallback renders counts without inventing text, and recognizes aliases/backend", () => {
  assert.match(
    htmlOf(() => Thinking({ tokens: 37, model: "haiku" })),
    /37 tokens of thinking/,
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
      /The provider sent no thinking text in this turn/,
    );
  assert(
    !renderToString(() => Thinking({ model: "custom-other" })).includes(
      "The provider sent no thinking text in this turn",
    ),
  );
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
  assert.doesNotMatch(html, / The text of this part has not come back yet\.</); // No char count while running
});

test("the closed row of a thought of Claude stays at its end, that of another model at its beginning", () => {
  const reasoning = "I read the code first.\n\nThen I look at the tests.\n\n先改桥接，再补测试。\n";
  const line = (props: object) => htmlOf(() => Thinking({ reasoning, ...props })).match(/class="s">([^<]*)</)?.[1];
  assert.equal(line({ model: "claude-opus-5-6" }), "先改桥接，再补测试。");
  assert.equal(line({ backend: "claude-bridge" }), "先改桥接，再补测试。");
  assert.equal(line({ model: "gpt-5.5" }), "I read the code first.");
  assert.equal(
    line({ model: "claude-opus-5-6", deferred: true }),
    "I read the code first.",
    "only the beginning is here",
  );
});

test("a thought keeps its last title when the turn goes on, alone and among the tools", () => {
  const titles = "Reading the code.\nPlanning the change.\n";
  const turn = (model: string, parts: object[]) => {
    restartEvents();
    const events = [
      nextEvent("input.enqueued", { input_id: "i1", message_id: "u1", text: "check it" }),
      nextEvent("run.started", { input_ids: ["i1"], model }, "r1"),
      ...parts.map((data) => nextEvent("call_id" in data ? "tool.state" : "message.part", { ...data }, "r1")),
    ];
    return visibleText(sessionHtml(MessageList, events, "r1", []));
  };
  const thought = { message_id: "m", step_id: "a", kind: "reasoning", text: titles };
  const alone = [thought, { message_id: "m", step_id: "a", kind: "text", text: "先看一下。" }];
  assert.match(turn("claude-opus-5-6", alone), /Thoughts\s*Planning the change\.\s*先看一下。/);
  assert.match(turn("gpt-5.5", alone), /Thoughts\s*Reading the code\.\s*先看一下。/);

  const tool = (call_id: string) => ({ call_id, name: "read", state: "completed" });
  const among = [tool("t1"), thought, tool("t2"), { message_id: "m", step_id: "b", kind: "text", text: "好了。" }];
  setFoldOpen("group:t1", true);
  assert.match(turn("claude-opus-5-6", among), /Thoughts\s*Planning the change\./);

  const empty = [{ ...thought, text: "" }, alone[1]];
  assert.doesNotMatch(turn("claude-opus-5-6", empty), /Thoughts|no thinking text/);

  // A message that comes into the running turn takes the thoughts after it below itself.
  restartEvents();
  const joined = [
    nextEvent("input.enqueued", { input_id: "i1", message_id: "u1", text: "check it" }),
    nextEvent("run.started", { input_ids: ["i1"], model: "claude-opus-5-6" }, "r1"),
    nextEvent("message.part", { message_id: "m", step_id: "a", kind: "text", text: "先看一下。" }, "r1"),
    nextEvent("input.enqueued", { input_id: "i2", message_id: "u2", text: "the tests too" }),
    nextEvent("input.delivered", { input_id: "i2", effective_at: "next_step" }, "r1"),
    nextEvent("message.part", { ...thought, step_id: "b" }, "r1"),
    nextEvent("message.part", { message_id: "m", step_id: "b", kind: "text", text: "也看测试。" }, "r1"),
  ];
  assert.match(
    visibleText(sessionHtml(MessageList, joined, "r1", [])),
    /the tests too[\s\S]*Thoughts\s*Planning the change\.\s*也看测试。/,
  );
});

test("missing thinking is explained, and no thinking shows nothing", () => {
  assert.equal(
    visibleText(renderToString(() => Thinking({ status: "not_thought", tokens: 0, model: "claude-haiku-5-5" }))).trim(),
    "",
  );
  assert.match(
    visibleText(renderToString(() => Thinking({ status: "text_unavailable", tokens: 64 }))),
    /64 tokens of thinking\. The provider sent no text of the thinking/,
  );
  assert.match(
    visibleText(renderToString(() => Thinking({ model: "haiku" }))),
    /The provider sent no thinking text in this turn/,
  );
});

test("while the model thinks and no text has come, the row counts its tokens", () => {
  const row = (props: object) => htmlOf(() => Thinking({ live: true, ...props }));
  const counted = row({ tokens: 1234 });
  assert.match(counted, /<details class="fold act thinking-fold is-running"/);
  assert.match(visibleText(counted), /Thoughts\s*in progress · about 1,234 tokens\s*$/);
  setFoldOpen("think:counted", true);
  assert.match(row({ tokens: 1234, foldId: "think:counted" }), /The text of this part has not come back yet\./);
  const first = row({ tokens: 1234, foldId: "think:counted", reasoning: "先读代码" });
  assert.match(visibleText(first), /in progress · 先读代码/);
  assert.doesNotMatch(first, /about 1,234 tokens|The text of this part has not come back yet\./);
  assert.equal(visibleText(row({})).trim(), "", "nothing is counted and nothing has come");
});

test("a running turn shows one row for the thought that is being counted, at its end", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { input_id: "i1", message_id: "u1", text: "check it" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("message.part", { message_id: "m", step_id: "a", kind: "text", text: "先看一下。" }, "r1"),
    nextEvent("tool.state", { call_id: "t1", name: "read", state: "completed" }, "r1"),
  ];
  const block = {
    session_id: "s",
    message_id: "m",
    rev: "9",
    text: "先看一下。",
    role: "assistant",
    thinking_tokens: 800,
  };
  const rows = (html: string) => html.match(/thinking-fold/g)?.length ?? 0;
  const afterTool = sessionHtml(MessageList, events, "r1", [block]);
  assert.equal(rows(afterTool), 1);
  assert.match(visibleText(afterTool), /先看一下。[\s\S]*Thoughts\s*in progress · about 800 tokens/);

  const thought = nextEvent(
    "message.part",
    { message_id: "m", step_id: "b", kind: "reasoning", text: "想清楚了" },
    "r1",
  );
  const live = [{ ...block, reasoning: "想清楚了" }];
  const thinking = sessionHtml(MessageList, [...events, thought], "r1", live);
  assert.equal(rows(thinking), 1, "the count belongs to the thought whose text is there");
  assert.match(visibleText(thinking), /in progress · 想清楚了\s*800 tok/);

  const ended = nextEvent("run.finished", { status: "succeeded" }, "r1");
  assert.equal(rows(sessionHtml(MessageList, [...events, ended], null, [block])), 0);
});
