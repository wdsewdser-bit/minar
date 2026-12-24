import assert from "node:assert/strict";
import { test } from "node:test";
import type { DurableEvent } from "../../src/types.ts";
import { button, click, findAll, mountServer, mountWith, stubPage, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { SubagentDetail } = await load("/src/features/subagents/SubagentDetail.tsx");
const { SubagentList } = await load("/src/features/subagents/SubagentList.tsx");
const { applyChildMessageContent } = await load("/src/features/subagents/childView.ts");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

test("a list that could not be loaded names the children it is missing and can be retried", (t) => {
  stubPage(t);
  let retries = 0;
  const { root, dispose } = mountWith(nodes, SubagentList, {
    sessionId: "parent",
    items: [],
    loading: false,
    error: "timeout",
    serverTotal: 2,
    now: 0,
    doneOpen: null,
    onDoneToggle() {},
    onOpen() {},
    onRetry: () => retries++,
    memory: { sessionId: "", scrollTop: 0 },
  });
  t.after(dispose);
  const text = textOf(root);
  assert.match(text, /列表加载失败.*timeout/);
  assert.match(text, /服务端记录了 2 个子代理/);
  assert.doesNotMatch(text, /暂无子代理记录/);
  click(button(root, "重试"));
  assert.equal(retries, 1);
});

test("a full text that could not be loaded keeps the preview and can be retried", async (t) => {
  stubPage(t);
  const [events, setEvents] = createSignal([
    {
      event_id: "e1",
      stream_id: "child",
      seq: "1",
      gseq: "1",
      type: "message.finalized",
      event_version: 1,
      at_ms: 0,
      data: { message_id: "m1", role: "assistant", text: "REPORT-PREVIEW", content_deferred: true },
    } as DurableEvent,
  ]);
  const asked: string[][] = [];
  const { root, dispose } = mountWith(nodes, SubagentDetail, {
    get view() {
      return { id: "child", loading: false, events: events() };
    },
    tab: "log",
    now: 0,
    onTab() {},
    onScroll() {},
    showLatest: false,
    onLatest() {},
    footer: () => null,
    readMessage: async (...ids: string[]) => {
      if (asked.push(ids) === 1) throw new Error("timeout");
      setEvents((prev: DurableEvent[]) => applyChildMessageContent(prev, "m1", "REPORT-PREVIEW and the conclusion"));
    },
  });
  t.after(dispose);
  const alerts = () => findAll(root, (node) => node.props.role === "alert").map(textOf);

  click(button(root, "加载完整正文"));
  await settle();
  assert.match(alerts().join(), /正文加载失败.*timeout/);
  assert.match(textOf(root), /REPORT-PREVIEW/);
  click(button(root, "重试加载完整正文"));
  await settle();
  assert.match(textOf(root), /and the conclusion/);
  assert.deepEqual(alerts(), []);
  assert.equal(button(root, "加载完整正文"), undefined);
  assert.deepEqual(asked, [
    ["child", "m1"],
    ["child", "m1"],
  ]);
});
