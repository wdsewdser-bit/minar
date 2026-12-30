import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { renderToString } from "solid-js/web";
import { event, runEvent } from "../helpers/events.ts";
import { mountServer, mountWith, stubPage, textOf } from "../helpers/mountNodes.ts";
import { sessionHtml, sessionWith } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, nodes } = await mountServer();

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

function mounted(t: TestContext, props: object) {
  let dispose = () => {};
  t.after(() => dispose());
  stubPage(t);
  const given = Object.getOwnPropertyDescriptors(props);
  const view = mountWith(
    nodes,
    MessageList,
    Object.defineProperties({ session: null, live: [], noProvider: false, waiting: null }, given),
  );
  dispose = view.dispose;
  return textOf(view.root);
}

const session = { session_id: "s1", events: [], messages: [] };

const { load: loadHtml } = await ssrServer();

test("an empty timeline says why it is empty", (t) => {
  const reasons: Array<[object, RegExp]> = [
    [{ noProvider: true }, /^There is no provider to use yet, so no conversation can start\.Set up a provider$/],
    [{ session, loading: true }, /^Loading the messages…$/],
    [{ session, loading: true, offline: true }, /^OfflineThe messages of this session are not on this device yet/],
    [{ session }, /^Start a conversationWrite a message below and send it\.$/],
    [{}, /^No session chosen/],
    [{ home: "What shall we do today?" }, /^What shall we do today\?$/],
  ];
  for (const [props, text] of reasons) assert.match(mounted(t, props), text);
});

test("the start page is built once", (t) => {
  let built = 0;
  mounted(t, {
    get home() {
      built++;
      return "What shall we do today?";
    },
  });
  assert.equal(built, 1);
});

test("a session whose history never loaded says so instead of loading forever", async () => {
  const { MessageList } = await loadHtml("/src/features/timeline/MessageList.tsx");
  const render = (offline: boolean) =>
    renderToString(() =>
      MessageList({
        session: sessionWith([], []),
        live: [],
        loading: true,
        offline,
        noProvider: false,
        waiting: null,
        unsupported: () => false,
      }),
    );
  assert.match(render(false), /Loading the messages…/);
  assert.match(
    render(true),
    /The messages of this session are not on this device yet\. They load when the connection is back\. Sessions that you opened before can still be read\./,
  );
  assert.doesNotMatch(render(true), /Loading the messages…/);
});

test("steps that only called tools do not each say how much was thought", async () => {
  const { MessageList } = await loadHtml("/src/features/timeline/MessageList.tsx");
  // GPT often sends no text of its thinking, and the steps of a persistent run have no other text.
  const step = (seq: number, text = "") =>
    runEvent(seq, "message.finalized", {
      message_id: `a${seq}`,
      role: "assistant",
      text,
      complete: true,
      raw_thinking_tokens: 100 + seq,
      thinking_status: "text_unavailable",
    });
  const usage = { input_tokens: 9000, output_tokens: 948, cache_read_tokens: 8000, cache_hit_rate: 0.89 };
  const turn = (...steps: ReturnType<typeof step>[]) =>
    sessionHtml(
      MessageList,
      [
        event(0, "input.enqueued", { input_id: "i1", message_id: "u1" }),
        runEvent(1, "run.started", { input_ids: ["i1"], run_id: "r1" }),
        runEvent(2, "message.finalized", { message_id: "u1", role: "user", text: "check it", complete: true }),
        ...steps,
        runEvent(9, "run.finished", { run_id: "r1", status: "succeeded", usage }),
      ],
      null,
    );
  const silent = turn(step(3), step(4), step(5));
  assert.doesNotMatch(silent, /of thinking/);
  assert.match(silent, /948/, "the usage of the turn still stands below it");
  const answered = turn(step(3), step(4, "All is well."));
  assert.match(answered, /104 tokens of thinking/);
  assert.doesNotMatch(answered, /103 tokens of thinking/);
});
