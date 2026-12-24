import { createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import { errorText } from "../../lib/errors.ts";
import { omitKey } from "../../lib/record.ts";
import { visibleClock, visibleTimer } from "../../lib/visibility.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError } from "../../rpc/codec.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { AppState, DurableEvent, SessionView, SubagentItem, TeamBoard } from "../../types.ts";
import type { SubagentLiveInfo } from "../timeline/ToolActivity.tsx";
import { buildChildSessionView } from "./childView.ts";
import { createChildSession } from "./createChildSession.ts";
import type { ListMemory } from "./SubagentPanel.tsx";
import { mergeSubagentItems, SubagentRefreshGate, subagentPanelPoll } from "./subagentPoll.ts";
import { splitSubagents } from "./subagents.ts";

function sameSubagentItems(a: readonly SubagentItem[], b: readonly SubagentItem[]): boolean {
  return a.length === b.length && a.every((item, i) => item === b[i] || JSON.stringify(item) === JSON.stringify(b[i]));
}

export function createSubagentSync(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  ready: () => boolean;
  activeSession: () => SessionView | null;
  activeSessionId: () => string | null;
  activeEvents: () => DurableEvent[];
  activeRunId: () => string | null;
  /** The tab with the team board and the subagents is on screen. */
  agentsTabOpen: () => boolean;
}) {
  const [subagentsBySession, setSubagentsBySession] = createSignal<Record<string, SubagentItem[]>>({});
  const [teamBoards, setTeamBoards] = createSignal<Record<string, TeamBoard | undefined>>({});
  const [subagentCountsBySession, setSubagentCountsBySession] = createSignal<Record<string, number>>({});
  const [subagentListLoading, setSubagentListLoading] = createSignal(false);
  const [subagentListErrors, setSubagentListErrors] = createSignal<Record<string, string>>({});
  const [subagentDoneOpen, setSubagentDoneOpen] = createSignal<boolean | null>(null);
  /** Where the list was left; it changes on every scroll event, so it is no signal. */
  const listMemory: ListMemory = { sessionId: "", scrollTop: 0 };
  const [subagentListNow, setSubagentListNow] = createSignal(Date.now());

  const subagentRefreshGate = new SubagentRefreshGate();

  async function refreshSubagents(sessionId: string, includeBoard = false) {
    if (!subagentRefreshGate.tryEnter(sessionId, includeBoard)) return;
    try {
      const res = await opts.client.call("session.subagents", {
        session_id: sessionId,
        limit: 200,
        ...(includeBoard ? { include_team_board: true } : {}),
      });
      if (includeBoard) setTeamBoards((prev) => ({ ...prev, [sessionId]: res.team_board }));
      setSubagentsBySession((prev) => ({ ...prev, [sessionId]: res.items ?? [] }));
      setSubagentCountsBySession((prev) => ({ ...prev, [sessionId]: (res.items ?? []).length }));
      setSubagentListErrors((prev) => omitKey(prev, sessionId));
    } catch (error) {
      if (error instanceof RpcError && error.isCapabilityUnsupported) return;
      setSubagentListErrors((prev) => ({
        ...prev,
        [sessionId]: errorText(error),
      }));
    } finally {
      if (subagentRefreshGate.leave(sessionId) && opts.agentsTabOpen() && opts.state().activeSessionId === sessionId) {
        void refreshSubagents(sessionId, true);
      }
    }
  }

  let subagentFetchedKey = "";
  createEffect(() => {
    const sid = opts.state().activeSessionId;
    if (!opts.ready() || !sid) return;
    const key = `${opts.state().connection.serverInstanceId ?? ""}:${sid}`;
    if (key === subagentFetchedKey) return;
    subagentFetchedKey = key;
    if (!opts.agentsTabOpen()) void refreshSubagents(sid);
  });

  const activeSubagents = createMemo(
    () => {
      const sid = opts.activeSessionId();
      if (!sid) return [] as SubagentItem[];
      return mergeSubagentItems(subagentsBySession()[sid] ?? [], opts.activeEvents(), !opts.activeRunId());
    },
    [] as SubagentItem[],
    { equals: sameSubagentItems },
  );

  const subagentGroups = createMemo(() => splitSubagents(activeSubagents()));
  const runningSubagents = () => subagentGroups().running.length;
  const serverSubagentTotal = () => subagentCountsBySession()[opts.activeSession()?.session_id ?? ""] ?? 0;
  const subagentCount = createMemo(() => {
    const s = opts.activeSession();
    if (!s) return 0;
    return Math.max(activeSubagents().length, serverSubagentTotal());
  });

  const child = createChildSession({
    client: opts.client,
    safeRpc: opts.safeRpc,
    state: opts.state,
    activeSubagents,
  });

  const polled = createMemo(() => subagentPanelPoll(opts.agentsTabOpen(), runningSubagents() > 0));
  createEffect(() => {
    const sid = opts.state().activeSessionId;
    const mode = polled();
    if (!opts.ready() || !sid || !mode) return;
    onCleanup(visibleTimer(() => void refreshSubagents(sid, mode === "board"), 5000));
  });

  const durationsTick = createMemo(() => {
    const shown = child.childView();
    return runningSubagents() > 0 || (!!shown && !buildChildSessionView(shown.events).finished);
  });
  createEffect(() => {
    if (!durationsTick()) return;
    setSubagentListNow(Date.now());
    onCleanup(visibleClock(() => setSubagentListNow(Date.now()), 1000));
  });

  const subagentLookup = createMemo(() => {
    const byChild = new Map<string, SubagentItem>();
    const byCall = new Map<string, SubagentItem>();
    for (const item of activeSubagents()) {
      if (item.child_id) byChild.set(item.child_id, item);
      if (item.call_id) byCall.set(item.call_id, item);
    }
    return { byChild, byCall };
  });

  const subagentLive: SubagentLiveInfo = {
    lookup: (childId, callId) =>
      (childId ? subagentLookup().byChild.get(childId) : undefined) ??
      (callId ? subagentLookup().byCall.get(callId) : undefined),
    now: () => subagentListNow(),
  };

  async function loadSubagentList() {
    const sid = opts.state().activeSessionId;
    if (!sid || !opts.ready()) return;
    setSubagentListLoading(true);
    try {
      await refreshSubagents(sid, true);
    } finally {
      setSubagentListLoading(false);
    }
  }

  createEffect(
    on(
      () => opts.agentsTabOpen() && opts.ready() && opts.state().activeSessionId,
      (sid) => {
        if (sid) void loadSubagentList();
      },
    ),
  );

  const purgeSubagentCaches = (sid: string) => {
    setSubagentsBySession((prev) => omitKey(prev, sid));
    setTeamBoards((prev) => omitKey(prev, sid));
    setSubagentCountsBySession((prev) => omitKey(prev, sid));
    setSubagentListErrors((prev) => omitKey(prev, sid));
  };

  return {
    teamBoards,
    setTeamBoards,
    setSubagentCountsBySession,
    subagentListLoading,
    subagentListErrors,
    listMemory,
    subagentDoneOpen,
    setSubagentDoneOpen,
    subagentListNow,
    refreshSubagents,
    loadSubagentList,
    activeSubagents,
    runningSubagents,
    serverSubagentTotal,
    subagentCount,
    subagentLive,
    purgeSubagentCaches,
    ...child,
  };
}
