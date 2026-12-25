import { createMemo, createSignal } from "solid-js";
import { sessionGroupPref } from "../../lib/prefs.ts";
import { sameList } from "../../lib/sameList.ts";
import { sessionSortAtMs } from "../../state/selectors.ts";
import type { SessionView } from "../../types.ts";
import { activityGroup, filterSessions, isAutomated, projectName, type SessionFilter } from "./sessionFilter.ts";

export interface SessionListSource {
  parts: { active: SessionView[]; archived: SessionView[] };
  filter: SessionFilter;
  nowMs: number;
}

/** The quick filters of the active sessions: which ones pass, and what stands in an empty list. */
const PILLS = {
  all: { empty: "还没有会话，点上方“新建会话”开始", has: () => true },
  running: { empty: "没有运行中的会话", has: (s: SessionView) => !!s.activeRunId },
  attn: { empty: "没有等你批准的会话", has: (s: SessionView) => s.pendingPermissions.length > 0 },
  auto: { empty: "没有自动化创建的会话", has: isAutomated },
};
export type Pill = keyof typeof PILLS;
export const PILL_IDS = Object.keys(PILLS) as Pill[];

const projectOf = (s: SessionView | undefined) => projectName(s) ?? "默认目录";

/** Projects by their most recent session, the sessions of one project in the order they had. */
function byProject(sessions: SessionView[]): SessionView[] {
  const order = new Map<string, number>();
  for (const s of sessions) if (!order.has(projectOf(s))) order.set(projectOf(s), order.size);
  return [...sessions].sort((x, y) => order.get(projectOf(x))! - order.get(projectOf(y))!);
}

/** Which sessions the sidebar lists, in which order and under which headings. */
export function createSessionList(source: SessionListSource) {
  const [query, setQuery] = createSignal("");
  const [pill, setPill] = createSignal<Pill>("all");
  const archived = () => source.filter === "archived";
  const grouped = () => sessionGroupPref() === "project";

  const count = (id: Pill) => createMemo(() => source.parts.active.filter(PILLS[id].has).length);
  const running = count("running");
  const attn = count("attn");
  const withCount = (text: string, n: number) => (n ? `${text} ${n}` : text);
  const pillText = (id: Pill) =>
    ({ all: "全部", running: withCount("运行", running()), attn: withCount("待批", attn()), auto: "自动" })[id];

  const list = createMemo(() => {
    const found = filterSessions(source.parts, source.filter, query());
    const shown = archived() ? found : found.filter(PILLS[pill()].has);
    return grouped() ? byProject(shown) : shown;
  });
  const byId = createMemo(() => new Map(list().map((s) => [s.session_id, s])));
  // Rows are keyed by id: a session that changes while it runs keeps its row, and an open menu stays open.
  const ids = createMemo(() => list().map((s) => s.session_id), [], { equals: sameList });
  const groupOf = (id: string) => {
    const s = byId().get(id);
    return grouped() ? projectOf(s) : activityGroup(sessionSortAtMs(s), source.nowMs);
  };

  return {
    query,
    setQuery,
    pill,
    setPill,
    pillText,
    grouped,
    archived,
    ids,
    session: (id: string) => byId().get(id),
    /** The heading above this row, where a new group starts. */
    heading: (id: string, at: number) => (at === 0 || groupOf(ids()[at - 1]) !== groupOf(id) ? groupOf(id) : undefined),
    emptyText: () =>
      query().trim() ? `没有匹配“${query().trim()}”的会话` : archived() ? "没有已归档的会话" : PILLS[pill()].empty,
  };
}
