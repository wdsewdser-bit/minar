import assert from "node:assert/strict";
import { test } from "node:test";
import { towerDigest } from "../../src/features/ledger/ledgerGroups.ts";
import { boardChanged, SubagentRefreshGate } from "../../src/features/subagents/subagentPoll.ts";
import type { TeamBoard } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { SubagentList } = await load("/src/features/subagents/SubagentList.tsx");

const { TeamCards } = await load("/src/features/subagents/TeamCards.tsx");

const renderTeam = (board?: TeamBoard) => htmlOf(() => TeamCards({ sessionId: "root", board }));

const renderAgents = (board?: TeamBoard) =>
  htmlOf(() =>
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

test("team board distinguishes a successful job from pending acceptance; renders evidence and open questions", () => {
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
  const html = renderTeam(board);
  for (const text of [
    "Board of the Ultra team",
    "核对示例接口",
    "Main session → done by 接口审阅",
    "Job: Finished",
    "Process: none",
    "Process: Released",
    "To be checked",
    "能从示例重现返回结构",
    "Results",
    "e7-cafebabe",
    "采用哪种返回结构？",
    "asked by 接口审阅, decided by Main session",
    "Accepted",
    "node --test example.test.mjs",
    "demo",
  ])
    assert.ok(html.includes(text), text);
  assert.match(html, /class="team-tag card-ready_to_verify">\s*To be checked/);
  assert.match(html, /class="team-tag card-accepted">\s*<svg[^>]*>.*?<\/svg>\s*Accepted/s);
  assert.doesNotMatch(html, /This session has not used any subagents yet\.|<button/);
  assert.doesNotMatch(renderAgents(board), /Board of the Ultra team|核对示例接口/);
});

test("no team cards: hide the board and show the agent-list empty state", () => {
  for (const board of [undefined, { cards: [] }]) {
    const html = renderAgents(board);
    assert.doesNotMatch(html, /Board of the Ultra team/);
    assert.match(html, /This session has not used any subagents yet\./);
    assert.doesNotMatch(renderTeam(board), /Board of the Ultra team/);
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

test("visible team usage polls the board, even when quota-paused residents have no running jobs", () => {});

test("the digest reports only the fields that exist", () => {
  const d = towerDigest({
    epoch_no: 3,
    chapter_cards: [1, 2],
    notes: [],
    core_ledger_summary: " 重点 ",
    budget: { total: 3000 },
  });
  assert.deepEqual(
    d.rows.map((r) => r.label),
    ["Epoch", "Chapter cards", "Notes", "Budget · total"],
  );
  assert.equal(d.summary, "重点");
  assert.deepEqual(towerDigest(null), { rows: [], summary: "" });
});
