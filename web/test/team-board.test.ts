import assert from "node:assert/strict";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import { createServer } from "vite";
import solid from "vite-plugin-solid";
import { boardChanged, SubagentRefreshGate } from "../src/subagentCore.ts";
import type { TeamBoard } from "../src/types.ts";

const vite = await createServer({
  configFile: false, plugins: [solid({ ssr: true })],
  server: { middlewareMode: true }, appType: "custom",
});
after(() => vite.close());
const { SubagentList } = await vite.ssrLoadModule("/src/SubagentPanel.tsx");
const render = (board?: TeamBoard) => renderToString(() => SubagentList({
  sessionId: "root", items: [], board, loading: false, serverTotal: 0, now: 0,
  doneOpen: null, onDoneToggle() {}, onOpen() {}, memory: { sessionId: "root", scrollTop: 0 },
}));

test("idle sidebar distinguishes a successful job from pending acceptance; renders evidence and open questions", () => {
  const html = render({ cards: [{
    child: "reader", owner: "root", label: "接口审阅", task: "核对示例接口",
    job_state: "succeeded", card_state: "ready_to_verify",
    acceptance: { kind: "judgment", criterion: "能从示例重现返回结构" },
    artifacts: ["e7-cafebabe"], open_questions: [{ id: 3, asker: "reader", owner: "root", text: "采用哪种返回结构？" }],
  }, {
    child: "worker", owner: "root", label: "实现", task: "实现示例",
    job_state: "succeeded", card_state: "accepted",
    acceptance: { kind: "named_test", command: "node --test example.test.mjs", cwd: "demo" },
    artifacts: [], open_questions: [],
  }] }).replace(/<!--.*?-->/gs, "");
  for (const text of ["团队看板", "核对示例接口", "负责人：主会话 · 执行：接口审阅", "作业：完成", "验收状态：待验收",
    "能从示例重现返回结构", "e7-cafebabe", "采用哪种返回结构？", "接口审阅 提问，主会话 决定", "验收状态：已验收",
    "node --test example.test.mjs", "demo"]) assert.ok(html.includes(text), text);
  assert.doesNotMatch(html, /当前会话暂无子代理记录|<button/);
});

test("no team cards: ordinary sidebar and empty state remain unchanged", () => {
  for (const board of [undefined, { cards: [] }]) {
    const html = render(board);
    assert.doesNotMatch(html, /团队看板/);
    assert.match(html, /当前会话暂无子代理记录/);
  }
});

test("the last board change during a fetch causes one trailing read, even when polling has stopped", () => {
  const gate = new SubagentRefreshGate();
  assert.equal(gate.tryEnter("root"), true); // an ordinary progress request was already reading
  assert.equal(boardChanged("message.part"), false);
  for (const event of ["subagent.completed", "team.changed"]) {
    assert.equal(gate.tryEnter("root", boardChanged(event)), false);
  }
  assert.equal(gate.leave("root"), true);
  assert.equal(gate.tryEnter("root", true), true);
  assert.equal(gate.leave("root"), false);
});
