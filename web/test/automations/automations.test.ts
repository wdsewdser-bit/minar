import assert from "node:assert/strict";
import { test } from "node:test";
import {
  button,
  click,
  findAll,
  labelled,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  textOf,
  type,
} from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createRoot, createSignal } = await load("solid-js");
const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");
const { createAutomations } = await load("/src/features/automations/createAutomations.ts");
const { AutomationsCard } = await load("/src/features/automations/AutomationsCard.tsx");
const { AutomationsTab } = await load("/src/features/automations/AutomationsTab.tsx");
const { ConfirmHost } = await load("/src/components/ConfirmDialog.tsx");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

const nightly = {
  id: "a1",
  name: "夜间巡检",
  template: "generic",
  enabled: true,
  schedule: { kind: "hourly" },
  concurrency_limit: 1,
  prompt_template: "检查构建",
  completion_markers: ["[automation:done]"],
};
const weekly = { ...nightly, id: "a2", name: "每周整理", enabled: false };

type Task = Omit<typeof nightly, "schedule"> & { schedule: object; status?: object };

/** The real controller in front of a server with one list of tasks. */
function start(t: { after: (fn: () => void) => void }, options: { methods?: string[] } = {}) {
  const server = {
    tasks: [nightly] as Task[],
    /** Methods that fail like a lost connection. */
    failing: new Set<string>(),
    /** Every call except the reads of the list. */
    sent: [] as [string, unknown][],
    lists: 0,
    /** Set to answer the reads of the list by hand. */
    list: undefined as undefined | (() => Promise<object>),
  };
  const call = async (method: string, params?: any) => {
    if (method !== "automation.list") server.sent.push([method, params]);
    if (server.failing.has(method)) throw new Error("连接断开");
    if (method === "automation.list") {
      server.lists++;
      return server.list ? server.list() : { automations: server.tasks };
    }
    if (method === "automation.save") {
      const task = { ...params.automation, id: params.automation.id ?? "new" };
      server.tasks = [...server.tasks.filter((other) => other.id !== task.id), task];
      return { automation: task };
    }
    if (method === "automation.delete") server.tasks = server.tasks.filter((task) => task.id !== params.id);
    return { session_id: "0123456789abcdef" };
  };
  const methods = options.methods ?? ["list", "save", "delete", "run"];
  const notices: string[] = [];
  const feedback: string[] = [];
  let sessionsRead = 0;
  const [ready, setReady] = createSignal(true);
  const [inspectorOpen, setInspectorOpen] = createSignal(false);
  const tasks = createRoot((dispose: () => void) => {
    t.after(dispose);
    return createAutomations({
      client: { call, mutate: call },
      safeRpc: createSafeRpc((action: { message: string }) => notices.push(action.message)),
      ready,
      inspectorOpen,
      can: (method: string) => methods.includes(method.replace("automation.", "")),
      feedback: (message: string) => feedback.push(message),
      onRun: () => sessionsRead++,
    });
  });
  const mount = async (view: unknown, props: object = {}) => {
    const { root, dispose } = mountWith(nodes, view, {
      tasks,
      providers: [],
      pool: [],
      workspaceRoot: "D:/work",
      onConfigureProviders() {},
      onRecheckProvider: async () => {},
      onOpenSettings() {},
      ...props,
    });
    t.after(dispose);
    await settle();
    return root;
  };
  return { server, tasks, mount, notices, feedback, setReady, setInspectorOpen, sessionsRead: () => sessionsRead };
}

const alerts = (root: MountedNode) =>
  findAll(root, (node) => node.props.role === "alert").map((node) => textOf(node).trim());
const field = (root: MountedNode, label: string) => {
  const box = findAll(root, (node) => /^field\b/.test(node.props.class ?? "") && textOf(node).startsWith(label))[0];
  return findAll(box, (node) => node.tag === "input" || node.tag === "textarea")[0];
};
const choose = (root: MountedNode, label: string, option: string) => {
  click(labelled(root, label));
  click(findAll(root, (node) => node.props.role === "option" && textOf(node).trim() === option)[0]);
};
const submit = async (root: MountedNode) => {
  findAll(root, (node) => node.tag === "form")[0].props.onSubmit({ preventDefault() {} });
  await settle();
};
const flip = async (root: MountedNode, label: string) => {
  click(labelled(root, label));
  await settle();
  return labelled(root, label).props["aria-checked"];
};

test("a failed read is reported above the rows that are still there, and a retry ends it", async (t) => {
  const { server, mount } = start(t);
  server.failing.add("automation.list");
  const root = await mount(AutomationsCard);
  assert.match(alerts(root).join("|"), /^The scheduled tasks could not be read: 连接断开.*Try again$/);
  assert.doesNotMatch(
    textOf(root),
    /No scheduled tasks yet\. “New” makes one\./,
    "a failed read does not say that there are no tasks",
  );

  server.failing.clear();
  click(button(root, "Try again"));
  await settle();
  assert.deepEqual(alerts(root), []);
  assert.match(textOf(root), /夜间巡检/);

  server.failing.add("automation.list");
  click(button(root, "Refresh"));
  await settle();
  assert.match(textOf(root), /夜间巡检/);
  assert.match(alerts(root).join("|"), /^The scheduled tasks could not be read/);
});

test("the number of the tasks is there when the inspector opens, before anybody opens their tab", async (t) => {
  const { server, tasks, mount, setInspectorOpen, setReady } = start(t);
  server.tasks = [nightly, weekly, { ...nightly, id: "a3" }];
  await settle();
  assert.equal(server.lists, 0, "a closed inspector shows no number");
  setInspectorOpen(true);
  await settle();
  assert.deepEqual([server.lists, tasks.enabledCount()], [1, 2]);

  server.tasks = [nightly];
  setReady(false);
  setReady(true);
  await settle();
  assert.deepEqual([server.lists, tasks.enabledCount()], [2, 1], "a new connection brings the current number");

  setInspectorOpen(false);
  setInspectorOpen(true);
  await mount(AutomationsTab);
  assert.equal(server.lists, 3, "an inspector that opens on this tab asks once");
});

test("a slower answer to an earlier question does not bring old rows back", async (t) => {
  const { server, tasks } = start(t);
  const answers: ((rows: object[]) => void)[] = [];
  server.list = () => new Promise((resolve) => answers.push((automations) => resolve({ automations })));
  void tasks.refresh();
  void tasks.refresh();
  answers[1]([weekly]);
  await settle();
  assert.equal(tasks.loading(), false);
  answers[0]([nightly]);
  await settle();
  assert.deepEqual(
    tasks.items().map((task: Task) => task.id),
    ["a2"],
  );
});

test("the list is read when the connection is there, and again when it comes back", async (t) => {
  const { server, setReady, mount } = start(t);
  setReady(false);
  await mount(AutomationsCard);
  assert.equal(server.lists, 0);
  setReady(true);
  await settle();
  assert.equal(server.lists, 1);
  setReady(false);
  setReady(true);
  await settle();
  assert.equal(server.lists, 2);
});

test("a switch whose save failed goes back, and one that saved stays", async (t) => {
  const { server, mount, notices } = start(t);
  const root = await mount(AutomationsCard);
  server.failing.add("automation.save");
  assert.equal(await flip(root, "Turn on 夜间巡检"), true, "still enabled on the server, so shown as enabled");
  assert.deepEqual(notices, ["连接断开"]);
  server.failing.clear();
  assert.equal(await flip(root, "Turn on 夜间巡检"), false);
  assert.equal(server.tasks[0].enabled, false);
  assert.match(textOf(root), /Paused/);
});

test("the form keeps what is typed while the list is read, and sends the whole task", async (t) => {
  const { server, tasks, mount, feedback } = start(t);
  const root = await mount(AutomationsCard);
  click(button(root, "Edit the task"));
  type(field(root, "Name of the task"), " 每晚巡检 ");
  type(
    field(root, "Marks in the last answer that archive the session (separated by commas, optional)"),
    "[done], , [none]",
  );
  server.tasks = [{ ...nightly, status: { running: 1 } }, weekly];
  await tasks.refresh();
  assert.equal(field(root, "Name of the task").props.value, " 每晚巡检 ");

  await submit(root);
  assert.deepEqual(server.sent, [
    [
      "automation.save",
      {
        automation: {
          ...nightly,
          name: "每晚巡检",
          workspace_root: null,
          completion_markers: ["[done]", "[none]"],
        },
      },
    ],
  ]);
  assert.deepEqual(feedback, ["The task “每晚巡检” is saved"]);
  assert.equal(findAll(root, (node) => node.tag === "form").length, 0, "the form is closed");
  assert.match(textOf(root), /每晚巡检/);
});

test("a new task needs a name and a prompt, and a failed save keeps the form", async (t) => {
  const { server, mount, notices } = start(t);
  const root = await mount(AutomationsTab);
  click(button(root, "+ New"));
  assert.equal(field(root, "Working directory").props.value, "D:/work");
  await submit(root);
  assert.deepEqual(alerts(root), ["Give the task a name"]);
  type(field(root, "Name of the task"), "清理缓存");
  assert.deepEqual(alerts(root), []);
  await submit(root);
  assert.deepEqual(alerts(root), ["Write the prompt of the task"]);
  assert.deepEqual(server.sent, []);

  type(field(root, "Prompt of the task"), "删除旧缓存");
  server.failing.add("automation.save");
  await submit(root);
  assert.deepEqual(notices, ["连接断开"]);
  assert.equal(field(root, "Name of the task").props.value, "清理缓存");
  server.failing.clear();
  await submit(root);
  assert.equal(findAll(root, (node) => node.tag === "form").length, 0);
  assert.deepEqual(
    server.tasks.map((task) => [task.id, task.name]),
    [
      ["a1", "夜间巡检"],
      ["new", "清理缓存"],
    ],
  );
});

test("each kind of schedule sends only its own fields", async (t) => {
  const { server, mount } = start(t);
  const root = await mount(AutomationsCard);
  stubPage(t);
  const saved = async () => {
    await submit(root);
    click(button(root, "Edit the task"));
    return server.tasks[0].schedule;
  };
  click(button(root, "Edit the task"));
  choose(root, "Schedule", "At an interval (minutes)");
  type(field(root, "Minutes between two runs"), "99999");
  assert.deepEqual(await saved(), { kind: "interval", minutes: 10080 });
  type(field(root, "Minutes between two runs"), "");
  assert.deepEqual(await saved(), { kind: "interval", minutes: 60 });
  choose(root, "Schedule", "Cron expression");
  type(field(root, "Cron expression"), " 30 4 * * 1 ");
  assert.deepEqual(await saved(), { kind: "cron", expr: "30 4 * * 1" });
  assert.equal(field(root, "Cron expression").props.value, "30 4 * * 1");
  choose(root, "Schedule", "Only by hand");
  assert.deepEqual(await saved(), { kind: "manual" });
});

test("deleting asks first, in the inspector as well", async (t) => {
  const { root: host, dispose } = mountWith(nodes, ConfirmHost, {});
  t.after(dispose);
  const { server, mount } = start(t);
  server.tasks = [nightly, weekly];
  const root = await mount(AutomationsTab);
  click(button(root, "Delete"));
  assert.match(textOf(host), /Delete the scheduled task “夜间巡检”\?/);
  click(button(host, "Cancel"));
  await settle();
  assert.deepEqual(server.sent, []);
  click(button(root, "Delete"));
  click(button(host, "Delete"));
  await settle();
  assert.deepEqual(server.sent, [["automation.delete", { id: "a1" }]]);
  assert.doesNotMatch(textOf(root), /夜间巡检/);
  assert.match(textOf(root), /每周整理/);
});

test("a run names its button, stops the others and reads the sessions again", async (t) => {
  const { server, mount, feedback, sessionsRead } = start(t);
  server.tasks = [nightly, weekly];
  const root = await mount(AutomationsCard);
  const [first, second] = findAll(root, (node) => node.tag === "button" && textOf(node) === "Run now");
  click(first);
  assert.equal(textOf(first), "Starting…");
  assert.equal(second.props.disabled, true);
  await settle();
  assert.equal(textOf(first), "Run now");
  assert.equal(second.props.disabled, false);
  assert.deepEqual(feedback, ["The task has started (session 01234567)"]);
  assert.equal(sessionsRead(), 1);
});

test("a server without the methods shows no buttons for them", async (t) => {
  const { mount } = start(t, { methods: ["list"] });
  const root = await mount(AutomationsCard);
  assert.match(textOf(root), /夜间巡检/);
  assert.match(textOf(root), /This connection cannot save scheduled tasks\./);
  assert.equal(labelled(root, "Turn on 夜间巡检").props.disabled, true);
  for (const text of ["New task", "Run now", "Edit the task", "Delete"])
    assert.equal(button(root, text), undefined, text);
});
