import assert from "node:assert/strict";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { boardChanged, SubagentRefreshGate, subagentPanelPoll } from "../src/subagentCore.ts";
import type { TeamBoard } from "../src/types.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { SubagentList, TeamCards } = await vite.ssrLoadModule("/src/SubagentPanel.tsx");
const { SidePanel } = await vite.ssrLoadModule("/src/SidePanel.tsx");
const renderTeam = (board?: TeamBoard) => renderToString(() => TeamCards({ sessionId: "root", board }));
const renderAgents = (board?: TeamBoard) =>
  renderToString(() =>
    SubagentList({
      sessionId: "root",
      items: [],
      board,
      loading: false,
      serverTotal: 0,
      now: 0,
      doneOpen: null,
      onDoneToggle() {},
      onOpen() {},
      memory: { sessionId: "root", scrollTop: 0 },
    }),
  );
const renderTabs = (teamCount: number) =>
  renderToString(() =>
    SidePanel({
      tab: "agents",
      title: "",
      label: "右侧面板",
      docked: true,
      viewKey: "agents",
      agentCount: 13,
      teamCount,
      ledgerCount: 81,
      approvals: 0,
      onApprovals() {},
      onTab() {},
      onBack() {},
      onClose() {},
      children: "",
    }),
  ).replace(/<!--.*?-->/gs, "");

test("team tab distinguishes a successful job from pending acceptance; renders evidence and open questions", () => {
  const board: TeamBoard = {
    cards: [
      {
        child: "reader",
        owner: "root",
        label: "接口审阅",
        task: "核对示例接口",
        job_state: "succeeded",
        card_state: "ready_to_verify",
        acceptance: { kind: "judgment", criterion: "能从示例重现返回结构" },
        artifacts: ["e7-cafebabe"],
        open_questions: [{ id: 3, asker: "reader", owner: "root", text: "采用哪种返回结构？" }],
      },
      {
        child: "worker",
        owner: "root",
        label: "实现",
        task: "实现示例",
        job_state: "succeeded",
        resident_phase: "released",
        card_state: "accepted",
        acceptance: { kind: "named_test", command: "node --test example.test.mjs", cwd: "demo" },
        artifacts: [],
        open_questions: [],
      },
    ],
  };
  const html = renderTeam(board).replace(/<!--.*?-->/gs, "");
  for (const text of [
    "团队看板",
    "核对示例接口",
    "主会话 → 执行 接口审阅",
    "作业：完成",
    "驻留：未驻留",
    "驻留：已释放",
    "待验收",
    "能从示例重现返回结构",
    "产物",
    "e7-cafebabe",
    "采用哪种返回结构？",
    "接口审阅 提问，主会话 决定",
    "已验收",
    "node --test example.test.mjs",
    "demo",
  ])
    assert.ok(html.includes(text), text);
  assert.match(html, /class="team-tag card-ready_to_verify">\s*待验收/);
  assert.match(html, /class="team-tag card-accepted">\s*<svg[^>]*>.*?<\/svg>\s*已验收/s);
  assert.doesNotMatch(html, /这个会话还没有派过子代理。|<button/);
  assert.doesNotMatch(renderAgents(board), /团队看板|核对示例接口/);
  const tabs = renderTabs(board.cards.length);
  assert.match(
    tabs,
    /data-panel-tab="agents"[^>]*aria-selected="true"[^>]*>子代理 <span class="panel-tab-count">13<\/span>/,
  );
  assert.match(
    tabs,
    /data-panel-tab="team"[^>]*aria-selected="false"[^>]*>团队 <span class="panel-tab-count">2<\/span>/,
  );
  assert.match(
    tabs,
    /data-panel-tab="ledger"[^>]*aria-selected="false"[^>]*>账本 <span class="panel-tab-count">81<\/span>/,
  );
});

test("no team cards: hide the team tab and show the agent-list empty state", () => {
  for (const board of [undefined, { cards: [] }]) {
    const html = renderAgents(board);
    assert.doesNotMatch(html, /团队看板/);
    assert.match(html, /这个会话还没有派过子代理。/);
    assert.doesNotMatch(renderTeam(board), /团队看板/);
    assert.doesNotMatch(renderTabs(board?.cards.length ?? 0), /data-panel-tab="team"/);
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

test("visible team usage polls the board, even when quota-paused residents have no running jobs", () => {
  assert.equal(subagentPanelPoll(false, true, false), "board");
  assert.equal(subagentPanelPoll(false, true, true), "board");
  assert.equal(subagentPanelPoll(true, false, true), "items");
  assert.equal(subagentPanelPoll(true, false, false), undefined);
  assert.equal(subagentPanelPoll(false, false, true), undefined);
});
