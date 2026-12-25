import { createMemo, createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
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
  all: { empty: t("No sessions yet. Press “New session” above"), has: () => true },
  running: { empty: t("No session is running"), has: (s: SessionView) => !!s.activeRunId },
  attn: { empty: t("No session needs your approval"), has: (s: SessionView) => s.pendingPermissions.length > 0 },
  auto: { empty: t("No session comes from an automation"), has: isAutomated },
};
export type Pill = keyof typeof PILLS;
export const PILL_IDS = Object.keys(PILLS) as Pill[];

const projectOf = (s: SessionView | undefined) => projectName(s) ?? t("Default folder");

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
    ({
      all: t("All"),
      running: withCount(t("Active"), running()),
      attn: withCount(t("To approve"), attn()),
      auto: t("Automatic"),
    })[id];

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
      query().trim()
        ? t("No session matches “{query}”", { query: query().trim() })
        : archived()
          ? t("No archived sessions")
          : PILLS[pill()].empty,
  };
}
