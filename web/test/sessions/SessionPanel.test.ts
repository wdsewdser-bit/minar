import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { partitionSessions } from "../../src/state/selectors.ts";
import {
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
import { reactiveServer } from "../helpers/viteServer.ts";

const { load, nodes } = await mountServer();

const { createStore } = await load("solid-js/store");

const { SessionPanel } = await load("/src/features/sessions/SessionPanel.tsx");

const DAY = 86_400_000;

const NOW = new Date(2030, 5, 15, 12).getTime();

/** A session that was used today, in the default folder. */
const session = (session_id: string, fields: object = {}) => ({
  session_id,
  title: `Session ${session_id}`,
  pendingPermissions: [],
  activeRunId: null,
  archived: false,
  lastUserAtMs: NOW,
  lastActivityAtMs: NOW,
  ...fields,
});

type Session = ReturnType<typeof session>;

/** The sidebar with these active sessions; `set` changes its props as the app would. */
function openPanel(t: TestContext, active: Session[], props: object = {}) {
  stubPage(t);
  const calls: [string, string, boolean?][] = [];
  const spy = (name: string) => (s: Session, archive?: boolean) =>
    calls.push(archive === undefined ? [name, s.session_id] : [name, s.session_id, archive]);
  const [state, set] = createStore({ parts: { active, archived: [] }, filter: "active", nowMs: NOW, ...props });
  const { root, dispose } = mountWith(nodes, SessionPanel, {
    get parts() {
      return state.parts;
    },
    get filter() {
      return state.filter;
    },
    get offline() {
      return state.offline;
    },
    nowMs: NOW,
    activeSessionId: null,
    archivingId: null,
    canManage: true,
    onSelect: spy("select"),
    onArchive: spy("archive"),
    onRename: spy("rename"),
    onDelete: spy("delete"),
  });
  t.after(dispose);
  return { root, set, calls };
}

const rows = (root: MountedNode) => findAll(root, (node) => node.props["data-session-id"] !== undefined);

const ids = (root: MountedNode) => rows(root).map((row) => row.props["data-session-id"]);

/** The headings and the rows, from top to bottom. */
const outline = (root: MountedNode) =>
  findAll(root, (node) => node.props.class === "group-label" || node.props["data-session-id"] !== undefined).map(
    (node) => node.props["data-session-id"] ?? `# ${textOf(node)}`,
  );

const choose = (root: MountedNode, group: string, text: string) =>
  findAll(labelled(root, group), (node) => node.props.role === "radio" && textOf(node) === text)[0].props.onClick();

/** Opens the menu of a session and returns what it offers. */
function menu(root: MountedNode, title: string) {
  click(labelled(root, `会话操作：${title}`));
  return findAll(root, (node) => node.props.role === "menuitem");
}

test("sessions stand under the day they were used or under their project", (t) => {
  const alpha = { workspaceId: "w1", workspacePath: "C:\\work\\alpha" };
  const { root } = openPanel(t, [
    session("a"),
    session("b", alpha),
    session("c", { lastUserAtMs: NOW - DAY }),
    session("d", { ...alpha, lastUserAtMs: NOW - 9 * DAY }),
  ]);
  t.after(() => choose(root, "会话分组方式", "按时间"));
  assert.deepEqual(outline(root), ["# 今天", "a", "b", "# 昨天", "c", "# 更早", "d"]);
  assert.match(textOf(rows(root)[1]), /alpha/, "the row names the project");
  choose(root, "会话分组方式", "按项目");
  assert.deepEqual(outline(root), ["# 默认目录", "a", "c", "# alpha", "b", "d"]);
  assert.doesNotMatch(textOf(rows(root)[2]), /alpha/, "the heading does");
});

test("a session that changes keeps its row, and the others too", (t) => {
  const { root, set } = openPanel(t, [session("a"), session("b")]);
  const before = rows(root);
  set("parts", "active", [session("a", { activeRunId: "r1", title: "New title" }), session("b")]);
  assert.match(textOf(before[0]), /New title.*运行中/);
  assert.ok(rows(root).every((row, i) => row === before[i]));
  set("parts", "active", [session("b"), session("a")]);
  assert.ok(rows(root)[0] === before[1] && rows(root)[1] === before[0], "a new order moves the rows");
});

test("a session that waits for an answer says so, even while it runs", (t) => {
  const { root } = openPanel(t, [
    session("a", { activeRunId: "r1", pendingPermissions: [{}] }),
    session("b", { activeRunId: "r2", subagentCount: 2 }),
  ]);
  assert.match(textOf(rows(root)[0]), /等你批准/);
  assert.match(textOf(rows(root)[1]), /运行中 · 2 个子代理/);
  assert.deepEqual(findAll(labelled(root, "会话筛选"), (node) => node.props.role === "radio").map(textOf), [
    "全部",
    "运行 2",
    "待批 1",
    "自动",
  ]);
  choose(root, "会话筛选", "待批 1");
  assert.deepEqual(ids(root), ["a"]);
});

test("the search looks at titles and folders", (t) => {
  const { root } = openPanel(t, [
    session("a", { title: "写周报" }),
    session("b", { workspaceId: "w1", workspacePath: "/home/x/Reports" }),
  ]);
  const search = (text: string) => type(labelled(root, "搜索会话"), text);
  search(" 周报 ");
  assert.deepEqual(ids(root), ["a"]);
  search("reports");
  assert.deepEqual(ids(root), ["b"]);
  search("nothing");
  assert.match(textOf(root), /没有匹配“nothing”的会话/);
});

test("an empty list says what is missing", (t) => {
  const { root } = openPanel(t, [session("a")]);
  const missing = (pill: string) => {
    choose(root, "会话筛选", pill);
    return textOf(findAll(root, (node) => node.props.class === "empty-hint")[0]);
  };
  assert.equal(missing("运行"), "没有运行中的会话");
  assert.equal(missing("待批"), "没有等你批准的会话");
  assert.equal(missing("自动"), "没有自动化创建的会话");
  const { root: fresh } = openPanel(t, []);
  assert.match(textOf(fresh), /还没有会话，点上方“新建会话”开始/);
});

test("a running session can be renamed, but not archived or deleted", (t) => {
  const { root, calls } = openPanel(t, [session("a"), session("b", { activeRunId: "r1" })]);
  for (const item of menu(root, "Session b")) if (!item.props.disabled) click(item);
  assert.deepEqual(calls, [["rename", "b"]]);
  const [, archive, remove] = menu(root, "Session b");
  assert.match(textOf(archive), /请先停止再归档/);
  assert.match(textOf(remove), /请先停止再删除/);
  click(labelled(root, "会话操作：Session b"));
  click(menu(root, "Session a")[1]);
  click(menu(root, "Session a")[2]);
  assert.deepEqual(calls.slice(1), [
    ["archive", "a", true],
    ["delete", "a"],
  ]);
});

test("without a connection the list can be read and searched, but nothing can be changed", (t) => {
  const { root, set, calls } = openPanel(t, [session("a")], { offline: true });
  const create = findAll(root, (node) => node.props.class === "new-session")[0];
  assert.deepEqual([create.props.disabled, labelled(root, "搜索会话").props.disabled], [true, undefined]);
  assert.match(create.props.title, /连接已断开：已加载的会话仍可浏览/);
  assert.ok(menu(root, "Session a").every((item) => item.props.disabled));
  click(findAll(root, (node) => node.props.class === "session-main")[0]);
  assert.deepEqual(calls, [["select", "a"]]);
  set({ offline: false });
  assert.equal(create.props.disabled, undefined);
});

test("live text does not rebuild the list of sessions", async () => {
  const { load } = await reactiveServer();
  const solid = (await load("solid-js")) as typeof import("solid-js");
  const stateMod = (await load("/src/state/store.ts")) as typeof import("../../src/state/store.ts");
  solid.createRoot((dispose) => {
    try {
      const { state, dispatch } = stateMod.createAppStore();
      // Populate 120 sessions to simulate real sidebar workload.
      const items = Array.from({ length: 120 }, (_, i) => ({
        session_id: `s-${i}`,
        title: `Session ${i}`,
        last_activity_at_ms: 1_700_000_000_000 + i * 1000,
        archived: false,
      }));
      dispatch({ type: "session.directory_synced", items });
      dispatch({ type: "session.select", sessionId: "s-0" });

      let sidebarComputes = 0;
      const sidebarParts = solid.createMemo(() => {
        sidebarComputes++;
        return partitionSessions(state().sessions);
      });
      assert.equal(sidebarParts().active.length, 120);
      const before = sidebarComputes;

      let liveComputes = 0;
      const activeLiveText = solid.createMemo(() => {
        liveComputes++;
        return state().sessions["s-0"]?.liveBlocks["m-live"]?.text ?? "";
      });
      assert.equal(activeLiveText(), "");

      let text = "";
      for (let i = 1; i <= 50; i++) {
        text += `tok${i} `;
        dispatch({
          type: "stream.snapshot",
          block: { session_id: "s-0", message_id: "m-live", rev: String(i), text },
        });
      }
      assert.equal(activeLiveText().includes("tok50"), true);
      assert.equal(sidebarParts().active.length, 120);
      assert.equal(sidebarComputes, before, "live output must NOT recompute sidebar session partitions");
      assert.ok(liveComputes >= 2, "active streaming block memo must react to deltas");
    } finally {
      dispose();
    }
  });
});
