import assert from "node:assert/strict";
import test, { after } from "node:test";
import { createComponent, renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { buildChildSessionView, latestChildReport, mergeSubagentItems } from "../src/subagentCore.ts";
import { turnFlow } from "../src/turnCore.ts";
import type { DurableEvent, SubagentItem } from "../src/types.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { ReportLine, ToolActivity } = await vite.ssrLoadModule("/src/ToolActivity.tsx");

const IMG = {
  url: "/api/sessions/child/attachments/att_tool_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  width: 640,
  height: 480,
  path: "D:/ws/shot.png",
};
const ev = (seq: number, type: string, data: Record<string, unknown>, stream = "s1"): DurableEvent =>
  ({
    event_id: stream + seq,
    gseq: String(seq),
    seq: String(seq),
    stream_id: stream,
    run_id: "r1",
    event_version: 1,
    at_ms: seq,
    type,
    data,
  }) as unknown as DurableEvent;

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
  const plain = renderToString(() => createComponent(ReportLine, { text: "只有文字" }));
  assert.ok(plain.includes("只有文字"));
  assert.doesNotMatch(plain, /chat-img-thumb/);
});

test("step list report row shows its images", () => {
  const events = [
    ev(5, "tool.state", {
      call_id: "rep",
      name: "report",
      state: "completed",
      arguments: { text: "截图" },
      images: [IMG],
    }),
  ];
  const html = renderToString(() => createComponent(ToolActivity, { events }));
  assert.ok(html.includes("截图"));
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
    ev(5, "tool.state", { call_id: "c", name: "report", state: "failed", arguments: { text: "被拒" } }, "child"),
  ];
  const view = buildChildSessionView(events);
  assert.equal(view.latestReport?.text, "第二步");
  assert.deepEqual(view.latestReport?.images, [IMG]);
  assert.equal(latestChildReport([]), undefined);
});

test("subagent list keeps the server-provided latest report when merging live cards", () => {
  const server: SubagentItem[] = [
    {
      child_id: "child",
      call_id: "call",
      child_session: true,
      state: "running",
      started_at_ms: 1,
      latest_report: { text: "进行中", images: [IMG] },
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
  assert.equal(merged[0].latest_report?.text, "进行中");
  assert.deepEqual(merged[0].latest_report?.images, [IMG]);
});
