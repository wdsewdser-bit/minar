import assert from "node:assert/strict";
import test from "node:test";
import {
  allAgentsStep,
  backLabel,
  createPanelNav,
  openStep,
  type PanelStack,
  type PanelView,
  panelHistoryState,
  panelTab,
  readPanelStack,
  selectTabStep,
  sessionSwitchStep,
} from "../src/panelNav.ts";

const ledger: PanelView = { kind: "ledger" };
const agents: PanelView = { kind: "agents" };
const child = (id: string, parentId = "ses_a"): PanelView => ({ kind: "agent", childId: id, parentId });

/** 浏览器历史的最小替身：go() 只记请求，flush() 才触发 popstate / go() is asynchronous like the real API. */
function fakeHistory() {
  const entries: unknown[] = [null];
  let index = 0;
  const queued: number[] = [];
  return {
    entries,
    get index() {
      return index;
    },
    get state() {
      return entries[index];
    },
    pushState(data: unknown) {
      entries.splice(index + 1);
      entries.push(structuredClone(data));
      index += 1;
    },
    replaceState(data: unknown) {
      entries[index] = structuredClone(data);
    },
    go(delta: number) {
      queued.push(delta);
    },
    flush(popstate: (state: unknown) => void) {
      for (const delta of queued.splice(0)) {
        index = Math.max(0, Math.min(entries.length - 1, index + delta));
        popstate(entries[index]);
      }
    },
    userBack(popstate: (state: unknown) => void) {
      index = Math.max(0, index - 1);
      popstate(entries[index]);
    },
    queued,
  };
}

function setup() {
  const history = fakeHistory();
  const changes: Array<{ stack: PanelStack; how: string }> = [];
  const timers: Array<() => void> = [];
  const nav = createPanelNav({
    history,
    token: "t1",
    onChange: (stack, _previous, how) => changes.push({ stack, how }),
    setTimer: (fn) => timers.push(fn),
    clearTimer: () => {},
  });
  const flush = () => history.flush((state) => nav.popstate(state));
  return { history, nav, changes, timers, flush };
}

test("list to detail and back keeps one history entry per level", () => {
  const { history, nav, flush } = setup();
  assert.equal(nav.open(agents), true);
  assert.equal(nav.open(child("c1")), true);
  assert.equal(history.index, 2);
  assert.deepEqual(
    nav.stack().map((v) => v.kind),
    ["agents", "agent"],
  );
  assert.equal(backLabel(nav.stack()), "返回列表");
  nav.back();
  assert.deepEqual(
    nav.stack().map((v) => v.kind),
    ["agents", "agent"],
    "state only changes on popstate",
  );
  flush();
  assert.deepEqual(nav.stack(), [agents]);
  assert.equal(history.index, 1);
  nav.back();
  flush();
  assert.deepEqual(nav.stack(), []);
  assert.equal(history.index, 0);
});

test("a detail opened from the timeline returns to the conversation and can switch to the list", () => {
  const { history, nav, flush } = setup();
  nav.open(child("c1"));
  assert.equal(backLabel(nav.stack()), "返回对话");
  nav.showAllAgents();
  assert.deepEqual(nav.stack(), [agents]);
  assert.equal(history.index, 1, "switching to the list replaces the entry instead of growing history");
  nav.open(child("c2"));
  nav.open(child("c3"));
  assert.deepEqual(nav.stack(), [agents, child("c3")], "switching between details does not stack");
  assert.equal(history.index, 2);
  nav.close();
  flush();
  assert.deepEqual(nav.stack(), []);
  assert.equal(history.index, 0);
});

test("root views swap in place or step back to an existing level", () => {
  assert.deepEqual(openStep([ledger], agents), { type: "replace", stack: [agents] });
  assert.deepEqual(openStep([agents, child("c1")], ledger), { type: "replace", stack: [agents, ledger] });
  assert.deepEqual(openStep([agents, child("c1")], agents), { type: "go", delta: -1 });
  assert.deepEqual(openStep([ledger], ledger), { type: "none" });
  assert.deepEqual(openStep([ledger], child("c1")), { type: "push", stack: [ledger, child("c1")] });
  assert.deepEqual(allAgentsStep([agents, ledger, child("c1")]), { type: "go", delta: -2 });
  assert.equal(backLabel([ledger, child("c1")]), "返回账本");
  assert.equal(backLabel([ledger]), undefined);
});

test("header tabs replace the current history entry, and a team detail returns to the board", () => {
  const { history, nav, flush, changes } = setup();
  const team: PanelView = { kind: "agents", tab: "team" };
  nav.open(agents);
  assert.equal(nav.selectTab("team"), true);
  assert.deepEqual(nav.stack(), [team]);
  assert.deepEqual(readPanelStack(history.state, "t1"), [team]);
  assert.equal(panelTab(nav.stack()[0]), "team");
  assert.equal(history.index, 1);
  assert.equal(changes.at(-1)?.how, "replace");
  assert.equal(nav.selectTab("team"), false);
  assert.equal(nav.selectTab("ledger"), true);
  assert.deepEqual(nav.stack(), [ledger]);
  assert.equal(nav.selectTab("team"), true);
  assert.equal(history.index, 1);
  const detail = child("c1", "ses_a");
  nav.open(detail);
  assert.equal(backLabel(nav.stack()), "返回团队");
  assert.deepEqual(selectTabStep(nav.stack(), "ledger"), { type: "none" });
  assert.equal(nav.followSession("ses_b"), true);
  flush();
  assert.deepEqual(nav.stack(), [team]);
  assert.equal(nav.followSession("ses_b"), false);
  history.userBack((state) => nav.popstate(state));
  assert.deepEqual(nav.stack(), []);
  assert.equal(history.index, 0);
  assert.deepEqual(selectTabStep([agents, ledger], "agents"), { type: "replace", stack: [agents, agents] });
});

test("browser back and forward restore whatever the entry holds", () => {
  const { history, nav, changes } = setup();
  nav.open(agents);
  nav.open(child("c1"));
  history.userBack((state) => nav.popstate(state));
  assert.deepEqual(nav.stack(), [agents]);
  history.userBack((state) => nav.popstate(state));
  assert.deepEqual(nav.stack(), []);
  assert.equal(changes.at(-1)?.how, "pop");
  nav.popstate(history.entries[2]);
  assert.deepEqual(nav.stack(), [agents, child("c1")]);
});

test("a second back before popstate is ignored and a lost popstate releases the lock", () => {
  const { history, nav, timers, flush } = setup();
  nav.open(agents);
  nav.open(child("c1"));
  assert.equal(nav.back(), true);
  assert.equal(nav.back(), false);
  assert.equal(nav.close(), false);
  assert.equal(history.queued.length, 1);
  flush();
  assert.deepEqual(nav.stack(), [agents]);
  history.queued.splice(0);
  nav.back();
  history.queued.splice(0);
  assert.equal(nav.open(ledger), false);
  timers.at(-1)!();
  assert.equal(nav.open(ledger), true);
});

test("an entry rewritten elsewhere closes the panel without walking history", () => {
  const { history, nav } = setup();
  nav.open(agents);
  history.replaceState(null);
  assert.equal(nav.close(), true);
  assert.deepEqual(nav.stack(), []);
  assert.equal(history.queued.length, 0);
});

test("state from another page load or malformed state is ignored", () => {
  const saved = panelHistoryState({ keep: 1 }, "t1", [agents]);
  assert.deepEqual(readPanelStack(saved, "t1"), [agents]);
  assert.equal(saved.keep, 1);
  assert.deepEqual(readPanelStack(saved, "t2"), []);
  assert.deepEqual(readPanelStack(null, "t1"), []);
  assert.deepEqual(readPanelStack({ minarPanel: { token: "t1", stack: [{ kind: "agent" }] } }, "t1"), []);
});

test("switching sessions drops detail views of the old session only", () => {
  assert.deepEqual(sessionSwitchStep([agents, child("c1", "ses_a")], "ses_b"), { type: "go", delta: -1 });
  assert.deepEqual(sessionSwitchStep([child("c1", "ses_a")], "ses_b"), { type: "go", delta: -1 });
  assert.deepEqual(sessionSwitchStep([agents, child("c1", "ses_a")], "ses_a"), { type: "none" });
  assert.deepEqual(sessionSwitchStep([ledger], "ses_b"), { type: "none" });
});
