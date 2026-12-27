import assert from "node:assert/strict";
import test from "node:test";
import { createComponent, renderToString } from "solid-js/web";
import { buildChildSessionView } from "../../src/features/subagents/childView.ts";
import { mergeSubagentItems } from "../../src/features/subagents/subagentPoll.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import type { SubagentItem } from "../../src/types.ts";
import { event } from "../helpers/events.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();
const { ReportLine } = await load("/src/features/timeline/ReportLine.tsx");
const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

const IMG = {
  url: "/api/sessions/child/attachments/att_tool_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  width: 640,
  height: 480,
  path: "D:/ws/shot.png",
};
const ev = (seq: number, type: string, data: Record<string, unknown>, stream_id = "s1") =>
  event(seq, type, data, { stream_id, event_id: stream_id + seq, run_id: "r1" });

test("report segment carries images from the completed event", () => {
  const flow = turnFlow([
    ev(1, "tool.state", { call_id: "rep", name: "report", state: "running", arguments: { text: "已完成首页" } }),
    ev(2, "tool.state", {
      call_id: "rep",
      name: "report",
      state: "completed",
      arguments: { text: "已完成首页", images: ["shot.png"] },
      images: [IMG],
    }),
  ]);
  const seg = flow.find((s) => s.kind === "report") as { text: string; images?: unknown[] };
  assert.equal(seg.text, "已完成首页");
  assert.deepEqual(seg.images, [IMG]);
});

test("report line renders a lazy thumbnail grid and plain text without images", () => {
  const html = renderToString(() =>
    createComponent(ReportLine, {
      text: "效果图如下",
      images: [IMG, { ...IMG, url: IMG.url.replace(/a{64}$/, "b".repeat(64)) }],
    }),
  );
  assert.match(html, /chat-img-grid/);
  assert.equal((html.match(/loading="lazy"/g) ?? []).length, 2);
  assert.ok(html.includes(IMG.url));
  const text = "**只有文字**，改了 `web/**/*.ts`";
  const plain = renderToString(() => createComponent(ReportLine, { text }));
  assert.ok(plain.includes("只有文字，改了 web/**/*.ts"), "a line shows no marks of Markdown");
  assert.doesNotMatch(plain, /chat-img-thumb/);
});

test("step list report row shows its images", () => {
  const events = [
    ev(5, "tool.state", {
      call_id: "rep",
      name: "report",
      state: "completed",
      arguments: { text: "a screenshot" },
      images: [IMG],
    }),
  ];
  const html = renderToString(() => createComponent(ToolActivity, { events }));
  assert.ok(html.includes("a screenshot"));
  assert.ok(html.includes(IMG.url));
});

test("child view exposes the latest completed report across rounds", () => {
  const events = [
    ev(
      1,
      "tool.state",
      { call_id: "a", name: "report", state: "completed", arguments: { text: "第一步" }, images: [] },
      "child",
    ),
    ev(2, "run.finished", { status: "succeeded" }, "child"),
    ev(3, "run.started", {}, "child"),
    ev(
      4,
      "tool.state",
      { call_id: "b", name: "report", state: "completed", arguments: { text: "第二步" }, images: [IMG] },
      "child",
    ),
    ev(5, "tool.state", { call_id: "c", name: "report", state: "failed", arguments: { text: "refused" } }, "child"),
  ];
  const view = buildChildSessionView(events);
  assert.equal(view.latestReport?.text, "第二步");
  assert.deepEqual(view.latestReport?.images, [IMG]);
  assert.equal(buildChildSessionView([]).latestReport, undefined);
});

test("child view takes the words before a tool call as progress until there is a report", () => {
  const say = (seq: number, text: string) =>
    ev(seq, "message.part", { message_id: `m${seq}`, kind: "text", text }, "child");
  const call = (seq: number, name = "run_code", args: Record<string, unknown> = {}) =>
    ev(seq, "tool.state", { call_id: `c${seq}`, name, state: "completed", arguments: args }, "child");
  const progress = (events: ReturnType<typeof ev>[]) => buildChildSessionView(events).latestReport?.text;
  const events = [say(1, "先读"), say(2, "解析器。"), call(3), say(4, " "), call(5), say(6, "没有问题。")];
  assert.equal(progress(events.slice(0, 2)), undefined, "it may still become the answer");
  assert.equal(progress(events), "先读解析器。");
  // The next round begins with a call, but the text before it was the answer of the last one.
  events.push(ev(7, "run.finished", { status: "succeeded" }, "child"), ev(8, "run.started", {}, "child"), call(9));
  assert.equal(progress(events), "先读解析器。");
  events.push(call(10, "report", { text: "读了一半" }), say(11, "再看一眼。"), call(12));
  assert.equal(progress(events), "读了一半");
});

test("subagent list keeps the server-provided latest report when merging live cards", () => {
  const server: SubagentItem[] = [
    {
      child_id: "child",
      call_id: "call",
      child_session: true,
      state: "running",
      started_at_ms: 1,
      latest_report: { text: "half done", images: [IMG] },
    },
  ];
  const live = [
    ev(2, "tool.state", {
      call_id: "call",
      name: "subagent",
      state: "running",
      child_id: "child",
      child_session: true,
    }),
  ];
  const merged = mergeSubagentItems(server, live, false);
  assert.equal(merged[0].latest_report?.text, "half done");
  assert.deepEqual(merged[0].latest_report?.images, [IMG]);
});
