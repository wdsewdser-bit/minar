import { createMemo } from "solid-js";
import { getSessionTimelineProjection } from "../features/timeline/projection.ts";
import { backgroundJobsFromEvents, partitionSessions } from "../state/selectors.ts";
import { createLogMemo } from "../state/store.ts";
import type { AppState } from "../types.ts";

/** The open session as the views read it, and the lists of all sessions. */
export function createActiveSession(state: () => AppState) {
  const activeSession = createMemo(() => {
    const sid = state().activeSessionId;
    return sid ? (state().sessions[sid] ?? null) : null;
  });
  const activeEvents = createLogMemo(() => activeSession()?.events ?? []);
  const partitionedSessions = createMemo(() => partitionSessions(state().sessions));
  const backgroundJobs = createMemo(() => backgroundJobsFromEvents(activeEvents()));
  return {
    activeSession,
    activeSessionId: createMemo(() => activeSession()?.session_id ?? null),
    activeEvents,
    activeRunId: createMemo(() => activeSession()?.activeRunId ?? null),
    activeArchived: createMemo(() => Boolean(activeSession()?.archived)),
    currentWindow: createMemo(() => getSessionTimelineProjection(activeEvents()).window),
    ledgerCount: () => (activeSession()?.pinnedItems.length ?? 0) + (activeSession()?.ledgerNotes.length ?? 0),
    liveBlockList: createMemo(() => Object.values(activeSession()?.liveBlocks ?? {})),
    pendingPermissions: () => activeSession()?.pendingPermissions ?? [],
    running: () => !!activeSession()?.activeRunId,
    runningBackgroundJobs: createMemo(() => backgroundJobs().filter((job) => job.state === "running")),
    partitionedSessions,
    activeSessions: createMemo(() => partitionedSessions().active),
    archivedSessions: createMemo(() => partitionedSessions().archived),
  };
}
