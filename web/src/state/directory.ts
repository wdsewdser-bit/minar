import { compareSeq, laterSeq } from "../lib/seq.ts";
import type { AppState, SessionView } from "../types.ts";
import type { ActionOf } from "./actions.ts";
import { applyUltra } from "./projectEvent.ts";
import { createEmptySession, sortSessions } from "./selectors.ts";

/**
 * The log of the open session says itself which run is open, once it holds the start or the end of a run. The directory
 * can be seconds ahead of it, and next to a run that the log does not know yet all work on the page would look dead.
 */
const logKnowsRun = (state: AppState, session: SessionView) =>
  state.activeSessionId === session.session_id &&
  session.events.some((e) => e.type === "run.started" || e.type === "run.finished");

export function directorySynced(state: AppState, action: ActionOf<"session.directory_synced">): AppState {
  const nextSessions: Record<string, SessionView> = { ...state.sessions };
  for (const item of action.items) {
    const sid = item.session_id;
    if (!sid || sid === "global") continue;
    const prev = nextSessions[sid] ?? createEmptySession(sid);
    const lastActivityAtMs = Math.max(prev.lastActivityAtMs ?? 0, item.last_active_at_ms ?? item.updated_at_ms ?? 0);
    const lastUserAtMs = Math.max(prev.lastUserAtMs ?? 0, item.last_user_at_ms ?? 0);
    const lastEventGseq =
      item.last_event_gseq && compareSeq(item.last_event_gseq, prev.lastEventGseq) > 0
        ? item.last_event_gseq
        : prev.lastEventGseq;
    const lastSeq = laterSeq(item.seq ?? "0", prev.lastSeq);
    // Do not let an older directory reply overwrite newer timeline state.
    const stale = compareSeq(item.last_event_gseq, prev.lastEventGseq) < 0;
    nextSessions[sid] = {
      ...prev,
      activeRunId:
        stale || item.active_run_id === undefined || logKnowsRun(state, prev) ? prev.activeRunId : item.active_run_id,
      origin: item.origin ?? prev.origin,
      workspaceId: item.workspace_id ?? prev.workspaceId,
      workspacePath: item.workspace_path ?? prev.workspacePath,
      title: stale ? prev.title : (item.title ?? prev.title),
      baselineTier: stale ? prev.baselineTier : (item.baseline_tier ?? prev.baselineTier),
      activeTier: stale ? prev.activeTier : (item.active_tier ?? prev.activeTier),
      archived: stale
        ? prev.archived
        : typeof item.archived === "boolean"
          ? item.archived
          : item.state === "archived"
            ? true
            : prev.archived,
      lastActivityAtMs: lastActivityAtMs > 0 ? lastActivityAtMs : prev.lastActivityAtMs,
      lastUserAtMs: lastUserAtMs > 0 ? lastUserAtMs : prev.lastUserAtMs,
      lastEventGseq,
      lastSeq,
    };
    if (!stale) nextSessions[sid] = applyUltra(nextSessions[sid], item.ultra, item.seq);
  }
  const activePool = sortSessions(Object.values(nextSessions).filter((s) => !s.archived));
  const keepActive =
    state.activeSessionId &&
    nextSessions[state.activeSessionId] &&
    (!nextSessions[state.activeSessionId].archived || state.activeSessionId === action.openedArchive)
      ? state.activeSessionId
      : null;
  const activeSessionId =
    action.keepHome && !state.activeSessionId
      ? null
      : (keepActive ?? activePool[0]?.session_id ?? state.activeSessionId ?? null);
  const nextWorkspaces = Array.isArray(action.workspaces) ? action.workspaces : state.workspaces;
  return {
    ...state,
    sessions: nextSessions,
    workspaces: nextWorkspaces,
    activeSessionId,
  };
}

/** The session is gone. When it was the open one, the newest that is left opens; an archived one comes last. */
export function withoutSession(state: AppState, sessionId: string): AppState {
  if (!state.sessions[sessionId]) return state;
  const remaining = { ...state.sessions };
  delete remaining[sessionId];
  const activePool = sortSessions(Object.values(remaining).filter((s) => !s.archived));
  const nextActive =
    state.activeSessionId === sessionId
      ? (activePool[0]?.session_id ?? sortSessions(Object.values(remaining))[0]?.session_id ?? null)
      : state.activeSessionId;
  return {
    ...state,
    sessions: remaining,
    activeSessionId: nextActive,
  };
}
