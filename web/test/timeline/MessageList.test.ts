import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { renderToString } from "solid-js/web";
import { mountServer, mountWith, stubPage, textOf } from "../helpers/mountNodes.ts";
import { sessionWith } from "../helpers/timeline.ts";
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
    [{ noProvider: true }, /^还没有可用的供应商，暂时无法发起对话。去配置供应商$/],
    [{ session, loading: true }, /^正在加载历史消息…$/],
    [{ session, loading: true, offline: true }, /^离线这个会话的历史还没加载到本机/],
    [{ session }, /^开始对话在下方输入问题后发送。$/],
    [{}, /^未选择会话/],
    [{ home: "今天做点什么？" }, /^今天做点什么？$/],
  ];
  for (const [props, text] of reasons) assert.match(mounted(t, props), text);
});

test("the start page is built once", (t) => {
  let built = 0;
  mounted(t, {
    get home() {
      built++;
      return "今天做点什么？";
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
  assert.match(render(false), /正在加载历史消息/);
  assert.match(render(true), /恢复连接后会自动加载/);
  assert.doesNotMatch(render(true), /正在加载历史消息/);
});
