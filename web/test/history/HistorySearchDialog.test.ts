import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import {
  button,
  click,
  findAll,
  labelled,
  mountServer,
  mountWith,
  stubPage,
  textOf,
  type,
} from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { HistorySearchDialog } = await load("/src/features/history/HistorySearchDialog.tsx");

const hit = (seq: number, fields: object = {}) => ({
  message_id: `m${seq}`,
  seq: String(seq),
  role: "assistant",
  at_ms: 0,
  snippet: `hit number ${seq}`,
  match_start: 0,
  match_end: 3,
  archived: false,
  ...fields,
});
const page = (hits: object[], next_cursor: string | null = null) => ({ hits, next_cursor, skipped_messages: 0 });

/** The dialog on a server whose answers the test gives by hand, oldest question first. */
function open(t: TestContext, props: object = {}) {
  stubPage(t);
  const asked: { method: string; params: any; answer: (value: unknown) => void }[] = [];
  const { root, dispose } = mountWith(nodes, HistorySearchDialog, {
    sessionId: "here",
    client: {
      call: (method: string, params: object) =>
        new Promise((resolve, reject) => {
          const answer = (value: unknown) => (value instanceof Error ? reject(value) : resolve(value));
          asked.push({ method, params, answer });
        }),
    },
    onJump: () => true,
    onClose() {},
    ...props,
  });
  t.after(dispose);
  return {
    root,
    asked,
    text: () => textOf(root),
    answer: async (value: unknown) => {
      asked.shift()!.answer(value);
      await new Promise((resolve) => setImmediate(resolve));
    },
    search: (query: string) => {
      type(labelled(root, "搜索会话正文"), query);
      findAll(root, (node) => node.tag === "form")[0].props.onSubmit({ preventDefault() {} });
    },
    hits: () => findAll(root, (node) => /history-hit\b/.test(node.props.class ?? "") && node.tag === "button"),
  };
}

test("the answer to a query that was changed meanwhile does not show up", async (t) => {
  const { search, answer, text, hits } = open(t);
  search("parser");
  search("lexer");
  await answer(page([hit(1)]));
  assert.match(text(), /正在搜索/);
  assert.equal(hits().length, 0);
  await answer(page([hit(2)]));
  assert.match(text(), /hit number 2/);
  assert.doesNotMatch(text(), /hit number 1|正在搜索/);
});

test("Enter that confirms a word in an input method starts no search", (t) => {
  const { root, search, asked } = open(t);
  const field = labelled(root, "搜索会话正文");
  field.props.onCompositionStart();
  search("解析器");
  assert.equal(asked.length, 0);
  field.props.onCompositionEnd();
  search("解析器");
  assert.equal(asked.length, 1);
});

test("a message that is not in the conversation is read here, and a failed piece is asked for again", async (t) => {
  const { root, search, answer, text, asked, hits } = open(t, { onJump: () => false });
  search("parser");
  await answer(page([hit(7)]));
  click(hits()[0]);
  const data = { message_id: "m7", role: "assistant", text: "begin", content_deferred: true };
  await answer({ events: [{ stream_id: "here", seq: "7", type: "message.finalized", data }] });
  await answer({ text: "first piece", next_offset: 8192 });
  click(button(root, "接着读正文"));
  await answer(new Error("timeout"));
  assert.match(text(), /first piece.*timeout/);
  click(button(root, "重试"));
  assert.equal(asked[0].params.offset, 8192);
  await answer({ text: ", second piece", next_offset: null });
  assert.match(text(), /first piece, second piece/);
  assert.doesNotMatch(text(), /timeout|接着读正文|重试/);
  click(button(root, "返回搜索结果"));
  assert.equal(hits().length, 1, "the results are still there");
  assert.equal(labelled(root, "搜索会话正文").props.value, "parser");
});

test("a search through all sessions says what failed and goes on where it stopped", async (t) => {
  const sessions = ["here", "second", "third"].map((id) => ({ session_id: id, title: `Session ${id}` }));
  const { root, search, answer, text, asked, hits } = open(t, { sessions, onJump: () => assert.fail("no jump") });
  findAll(root, (node) => node.props.type === "checkbox")[0].props.onChange({ currentTarget: { checked: true } });
  search("parser");
  await answer(page(Array.from({ length: 20 }, (_, i) => hit(i + 1))));
  assert.match(text(), /继续查找（还有 2 个会话未查完）/);
  click(button(root, "继续查找（还有 2 个会话未查完）"));
  await answer(new Error("timeout"));
  assert.equal(asked[0].params.session_id, "third");
  await answer(page([hit(99)]));
  assert.match(text(), /1 个会话搜索失败/);
  assert.match(text(), /Session third · 助手/);
  assert.equal(hits().length, 21);
  // Another session is read here: a jump would leave the conversation.
  click(hits()[20]);
  assert.deepEqual([asked[0].method, asked[0].params.session_id], ["session.events", "third"]);
});
