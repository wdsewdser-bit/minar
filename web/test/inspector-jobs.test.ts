import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { button, findAll, type MountedNode, mountServer, mountWith, stubPage, textOf } from "./mountNodes.ts";

const { load, nodes } = await mountServer();
const { createRoot, createSignal } = await load("solid-js");
const { createInspectorData } = await load("/src/appInspectorData.ts");
const { WorkbenchInspector } = await load("/src/WorkbenchInspector.tsx");
const { createSafeRpc } = await load("/src/appRpc.ts");

const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

/** Ends what a test mounted while the stubbed page is still there; hooks run in the order they are added. */
function disposeFirst(t: TestContext) {
  let dispose = () => {};
  t.after(() => dispose());
  return (end: () => void) => (dispose = end);
}

/** The jobs tab with a server that answers every list at once; a test changes what it answers. */
function jobsTab(t: TestContext, jobs: object[] = []) {
  const onEnd = disposeFirst(t);
  const page = stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let now = 0;
  t.mock.method(performance, "now", () => now);
  const server = { jobs, asked: 0 };
  const [tab, setTab] = createSignal("jobs");
  const [session, setSession] = createSignal({ session_id: "s1" });
  const [events, setEvents] = createSignal([] as object[]);
  const { data, dispose } = createRoot((dispose: () => void) => ({
    dispose,
    data: createInspectorData({
      client: {
        call: async (method: string) => {
          if (method === "daemon.list") return { daemons: [] };
          server.asked++;
          return { jobs: server.jobs };
        },
      },
      safeRpc: createSafeRpc(() => {}),
      ready: () => true,
      inspectorOpen: () => true,
      inspectorTab: tab,
      activeSession: session,
      activeEvents: events,
      advertisedMethods: () => ["job.list", "daemon.list"],
      unsupportedMethods: () => ({}),
      autoMakefun: () => undefined,
      setActionFeedback: () => {},
      refreshSessionDirectory: async () => true,
    }),
  }));
  onEnd(dispose);
  return {
    server,
    data,
    setTab,
    setEvents,
    /** Every event of a running turn replaces the session object. */
    touchSession: () => setSession({ session_id: "s1" }),
    setHidden(hidden: boolean) {
      page.document.hidden = hidden;
      page.document.dispatchEvent(new Event("visibilitychange"));
    },
    async pass(ms: number) {
      now += ms;
      t.mock.timers.tick(ms);
      await settle();
    },
  };
}

test("the jobs tab asks every five seconds while it is on screen, not on every event of the session", async (t) => {
  const { server, touchSession, pass, setHidden } = jobsTab(t);
  await settle();
  assert.equal(server.asked, 1);
  for (let i = 0; i < 5; i++) touchSession();
  await settle();
  assert.equal(server.asked, 1, "an event is no reason to ask");
  await pass(5000);
  assert.equal(server.asked, 2);
  setHidden(true);
  await pass(60_000);
  assert.equal(server.asked, 2, "nobody looks at a hidden page");
  setHidden(false);
  await pass(5000);
  assert.equal(server.asked, 3);
});

test("the badge follows the events of the session after the jobs tab is left", async (t) => {
  const { server, data, setTab, setEvents, pass } = jobsTab(t, [{ job_id: "j1", kind: "bash", state: "running" }]);
  const job = (seq: number, state: string) => ({
    seq,
    type: "job.changed",
    data: { job_id: "j1", kind: "bash", state, background: true },
  });
  setEvents([job(1, "running")]);
  await settle();
  assert.deepEqual(
    data.jobs().map((row: any) => row.state),
    ["running"],
  );
  setTab("context");
  setEvents([job(1, "running"), job(2, "completed")]);
  assert.deepEqual(
    data.jobs().map((row: any) => row.state),
    ["completed"],
  );
  await pass(60_000);
  assert.equal(server.asked, 1, "a closed tab does not ask");
  await data.refreshJobsAndDaemons();
  await pass(60_000);
  assert.equal(server.asked, 1, "an action that ends after the tab was left does not start the polling again");
});

function inspector(t: TestContext, props: object) {
  const onEnd = disposeFirst(t);
  stubPage(t);
  const noop = () => {};
  const defaults = {
    open: true,
    tab: "jobs",
    onTab: noop,
    onClose: noop,
    ready: true,
    session: null,
    diffFiles: [],
    contextUsage: null,
    currentWindow: { number: 1, fromStart: true },
    handoffUrgePercent: 65,
    handoffForcePercent: 75,
    daemonLogs: null,
    automations: [],
    ledgerCount: 0,
    subagentCount: 0,
    runningSubagents: 0,
    busyAction: "",
    canCancelJob: true,
    canControlDaemon: true,
  };
  // A spread would read the getters of the props once and end their updates.
  const live = Object.defineProperties(defaults, Object.getOwnPropertyDescriptors(props));
  const mounted = mountWith(nodes, WorkbenchInspector, live);
  onEnd(mounted.dispose);
  return mounted.root;
}

const badge = (root: MountedNode, text: RegExp) =>
  findAll(root, (node) => /^micro-badge/.test(node.props.class ?? "") && text.test(textOf(node)))[0];

test("a fresh list keeps the rows on the page, so a focused button stays focused", (t) => {
  const [jobs, setJobs] = createSignal([
    { job_id: "j1", kind: "bash", state: "running" },
    { job_id: "j2", kind: "bash", state: "running" },
  ]);
  const [daemons, setDaemons] = createSignal([{ daemon_id: "web", cmd: "npm run dev", state: "running", port: 5173 }]);
  const root = inspector(t, {
    get jobs() {
      return jobs();
    },
    get daemons() {
      return daemons();
    },
  });
  const stop = button(root, "停止");
  const logs = button(root, "日志");
  setJobs([
    { job_id: "j0", kind: "bash", state: "running" },
    { job_id: "j1", kind: "bash", state: "running" },
    { job_id: "j2", kind: "bash", state: "failed" },
  ]);
  setDaemons([{ daemon_id: "web", cmd: "npm run dev", state: "running", port: 5174 }]);
  const buttons = findAll(root, (node) => node.tag === "button");
  assert.ok(buttons.includes(stop), "the button of j1");
  assert.ok(buttons.includes(logs), "the button of the daemon");
  assert.ok(badge(root, /failed/), "the row of j2 shows its new state");
  assert.ok(badge(root, /:5174/), "the daemon row shows its new port");
  setJobs([]);
  assert.equal(findAll(root, (node) => textOf(node) === "j1").length, 0);
});

test("the badge of a daemon has the colour of its state", (t) => {
  const daemon = (state: string) => ({ daemon_id: state, cmd: "node server.mjs", state });
  const root = inspector(t, { jobs: [], daemons: ["running", "failed", "stopped"].map(daemon) });
  assert.deepEqual(
    [/running/, /failed/, /stopped/].map((state) => badge(root, state).props.class.trim()),
    ["micro-badge ok", "micro-badge warn", "micro-badge"],
  );
});
