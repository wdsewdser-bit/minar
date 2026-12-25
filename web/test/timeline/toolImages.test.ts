import assert from "node:assert/strict";
import { test } from "node:test";
import type { DurableEvent } from "../../src/types.ts";
import { baselineCommit, s1Event } from "../helpers/events.ts";
import { findAll, mountServer, mountWith } from "../helpers/mountNodes.ts";

const { load, nodes, solid } = await mountServer();

const { sessionImages } = await load("/src/features/attachments/gallery.ts");

const { ChatImageThumbs } = await load("/src/features/attachments/ChatImageThumbs.tsx");

const { createAppStore } = await load("/src/state/store.ts");

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("a card without images leaves the gallery alone, and images keep the order of the cards", () => {
  const image = (digit: string) => ({
    url: `/api/sessions/s1/attachments/att_tool_${digit.repeat(64)}`,
    width: 1,
    height: 1,
  });
  const gallery = () => sessionImages().map((item: { name: string }) => item.name);
  let updates = -1;
  const stop = solid.createRoot((dispose: () => void) => {
    solid.createMemo(() => {
      sessionImages();
      updates++;
    });
    return dispose;
  });
  const [images, setImages] = solid.createSignal(undefined);
  const first = mountWith(nodes, ChatImageThumbs, {
    name: () => "甲",
    get images() {
      return images();
    },
  });
  assert.equal(updates, 0, "every such card would make each new event walk all cards");
  const second = mountWith(nodes, ChatImageThumbs, { name: () => "乙", images: [image("b")] });
  assert.deepEqual(gallery(), ["乙"]);
  setImages([image("a")]);
  assert.deepEqual(gallery(), ["甲", "乙"], "an earlier card whose image arrives late keeps its place");
  setImages([]);
  assert.deepEqual(gallery(), ["乙"]);
  first.dispose();
  second.dispose();
  assert.deepEqual(gallery(), []);
  stop();
});

test("an event reaches only its own card, which still follows its call and its run", () => {
  const { state, dispatch } = createAppStore();
  let built = 0;
  const call = (seq: number, id: string, step: string) =>
    s1Event(seq, "tool.state", {
      call_id: id,
      name: "read",
      state: step,
      get rationale() {
        built++;
        return `step ${id}`;
      },
    });
  const say = (seq: number, id: string) =>
    s1Event(seq, "message.part", { message_id: id, step_id: id, kind: "text", text: `text ${id}` });
  const inRun = (e: DurableEvent) => ({ ...e, run_id: "r1" });
  dispatch(
    baselineCommit([
      s1Event(1, "session.created", { session_id: "s1", title: "t" }),
      s1Event(2, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "question" }),
      ...[
        s1Event(3, "run.started", { run_id: "r1", input_ids: ["i1"] }),
        say(4, "m1"),
        call(5, "甲", "succeeded"),
        say(6, "m2"),
        call(7, "乙", "running"),
        say(8, "m3"),
        call(9, "丙", "running"),
      ].map(inRun),
    ]),
  );
  const page = { hidden: false, addEventListener() {}, removeEventListener() {} };
  for (const key of ["document", "window"]) Object.defineProperty(globalThis, key, { configurable: true, value: page });
  const { root, dispose } = mountWith(nodes, MessageList, {
    get session() {
      return state().sessions.s1;
    },
    live: [],
    noProvider: false,
    waiting: null,
    unsupported: () => false,
    onConfigure() {},
    onPin() {},
    onRevert() {},
    onLoadFull() {},
    onSkipPrefetch: async () => {},
    onFeedback() {},
  });
  try {
    const dots = () =>
      findAll(root, (node) => String(node.props.class ?? "").startsWith("act-dot is-")).map((node) =>
        node.props.class.slice("act-dot is-".length),
      );
    /** How many call events the update read again. */
    const readBy = (e: DurableEvent) => {
      built = 0;
      dispatch({ type: "event.received", event: inRun(e) });
      return built;
    };
    assert.deepEqual(dots(), ["done", "running", "running"]);
    assert.equal(readBy(call(10, "乙", "succeeded")), 2, "only the two events of 乙 itself");
    assert.deepEqual(dots(), ["done", "done", "running"]);
    assert.equal(
      readBy(
        s1Event(11, "run.finished", { run_id: "r1", status: "cancelled", reason: "cancelled", pending_input_ids: [] }),
      ),
      0,
    );
    assert.deepEqual(dots(), ["done", "done", "stopped"], "a call cut off by its run stops spinning");
  } finally {
    dispose();
    for (const key of ["document", "window"]) Reflect.deleteProperty(globalThis, key);
  }
});
