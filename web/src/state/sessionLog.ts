import { compareSeq, laterSeq } from "../lib/seq.ts";
import type { AppState, DurableEvent, QuotaBucketStatus, SessionView } from "../types.ts";
import type { ActionOf } from "./actions.ts";
import { applyEventToSession } from "./applyEvent.ts";
import {
  carriesMessageText,
  hydrateReplayEvent,
  type LoadedFinalizedContent,
  loadedFinalizedText,
} from "./loadedText.ts";
import { createEmptySession, sortSessions } from "./selectors.ts";

function freshReplaySession(sid: string, previous?: SessionView): SessionView {
  return {
    ...createEmptySession(sid, previous?.title),
    workspaceId: previous?.workspaceId,
    workspacePath: previous?.workspacePath,
    origin: previous?.origin,
    ultra: previous?.ultra,
    ultraSeq: previous?.ultraSeq,
  };
}

export function commitBaseline(state: AppState, action: ActionOf<"baseline.commit">): AppState {
  const { baseline } = action;
  const nextSessions = { ...state.sessions };
  // A baseline owns its requested streams, not other cached sessions.
  const replaced = new Set(baseline.sessionIds ?? []);
  for (const evt of baseline.timeline) if (evt.stream_id && evt.stream_id !== "global") replaced.add(evt.stream_id);
  for (const block of baseline.liveBlocks) replaced.add(block.session_id);
  const loaded = new Map<string, Map<string, LoadedFinalizedContent>>();
  const loadedTools = new Map<string, DurableEvent>();
  for (const sid of replaced) {
    const previous = state.sessions[sid];
    for (const event of previous?.events ?? []) {
      if (event.type === "tool.state" && event.data.replay_content_deferred === false)
        loadedTools.set(event.event_id, event);
    }
    loaded.set(sid, loadedFinalizedText(previous));
    nextSessions[sid] = freshReplaySession(sid, previous);
  }

  if (baseline.historyBeforeSeq && baseline.sessionIds?.length === 1) {
    nextSessions[baseline.sessionIds[0]].historyBeforeSeq = baseline.historyBeforeSeq;
  }

  // Group timeline events by stream_id
  const sortedTimeline = [...baseline.timeline].sort((a, b) => compareSeq(a.gseq, b.gseq));
  const deletedIds = new Set<string>();
  for (const evt of sortedTimeline) {
    if (evt.type === "session.deleted" && typeof evt.data?.session_id === "string") {
      deletedIds.add(evt.data.session_id);
      delete nextSessions[evt.data.session_id];
    }
  }
  const nextQuotaBuckets = { ...state.quotaBuckets };
  let nextCacheTtlRemainingMs = state.cacheTtlRemainingMs;
  let nextCacheTtlObservedAtMs = state.cacheTtlObservedAtMs;

  for (const evt of sortedTimeline) {
    if (evt.type === "quota.updated") {
      const qb = evt.data as unknown as QuotaBucketStatus;
      if (qb.quota_bucket_id) {
        nextQuotaBuckets[qb.quota_bucket_id] = qb;
      }
    }
    if (evt.type === "usage.recorded" && typeof evt.data?.cache_ttl_remaining_ms === "number") {
      nextCacheTtlRemainingMs = evt.data.cache_ttl_remaining_ms;
      nextCacheTtlObservedAtMs = evt.at_ms ?? Date.now();
    }
    const sid = evt.stream_id || "global";
    if (sid === "global" || deletedIds.has(sid)) continue;
    const cur = nextSessions[sid] ?? createEmptySession(sid);
    const cachedTool =
      evt.type === "tool.state" && evt.data.replay_content_deferred === true
        ? loadedTools.get(evt.event_id)
        : undefined;
    nextSessions[sid] = applyEventToSession(cur, cachedTool ?? hydrateReplayEvent(evt, loaded.get(sid)));
  }

  for (const block of baseline.liveBlocks) {
    const cur = nextSessions[block.session_id] ?? createEmptySession(block.session_id);
    if (cur.messages.some((m) => m.message_id === block.message_id && m.finalized)) {
      continue;
    }
    nextSessions[block.session_id] = {
      ...cur,
      liveBlocks: {
        ...cur.liveBlocks,
        [block.message_id]: block,
      },
    };
  }

  const sortedActive = sortSessions(Object.values(nextSessions).filter((s) => !s.archived));
  const sortedAll = sortSessions(Object.values(nextSessions));
  const keepExisting = state.activeSessionId && nextSessions[state.activeSessionId] ? state.activeSessionId : null;
  const activeSessionId =
    action.keepHome && !state.activeSessionId
      ? null
      : (keepExisting ?? sortedActive[0]?.session_id ?? sortedAll[0]?.session_id ?? null);

  return {
    ...state,
    sessions: nextSessions,
    activeSessionId,
    quotaBuckets: nextQuotaBuckets,
    cacheTtlRemainingMs: nextCacheTtlRemainingMs,
    cacheTtlObservedAtMs: nextCacheTtlObservedAtMs,
  };
}

export function toolContentLoaded(state: AppState, action: ActionOf<"tool.content.loaded">): AppState {
  const current = state.sessions[action.sessionId];
  if (!current) return state;
  const events = current.events.map((event) =>
    event.type === "tool.state" && event.seq === action.seq && event.data.replay_content_deferred === true
      ? { ...event, data: { ...event.data, ...action.fields, replay_content_deferred: false } }
      : event,
  );
  return { ...state, sessions: { ...state.sessions, [action.sessionId]: { ...current, events } } };
}

export function messageContentLoaded(state: AppState, action: ActionOf<"message.content.loaded">): AppState {
  const session = state.sessions[action.sessionId];
  if (!session) return state;
  const isReasoning = action.field === "reasoning";
  const updated = {
    ...session,
    messages: session.messages.map((m) =>
      m.message_id === action.messageId
        ? isReasoning
          ? { ...m, reasoning: action.text, reasoningDeferred: false }
          : { ...m, text: action.text, contentDeferred: false }
        : m,
    ),
    events: session.events.map((event) => {
      if (isReasoning) {
        return event.type === "message.finalized" && event.data.message_id === action.messageId
          ? { ...event, data: { ...event.data, reasoning: action.text, reasoning_deferred: false } }
          : event;
      }
      return carriesMessageText(event) && (event.data.message_id ?? event.data.input_id) === action.messageId
        ? { ...event, data: { ...event.data, text: action.text, content_deferred: false } }
        : event;
    }),
  };
  return { ...state, sessions: { ...state.sessions, [action.sessionId]: updated } };
}

export function historyPrepended(state: AppState, action: ActionOf<"session.history_prepended">): AppState {
  const current = state.sessions[action.sessionId];
  if (!current || current.archived || current.historyBeforeSeq !== action.before) return state;
  const loaded = loadedFinalizedText(current);
  const events = new Map(action.events.map((event) => [event.event_id, event]));
  for (const event of current.events) events.set(event.event_id, event);
  // Rebuild historical derivations in order without rewinding the live/CAS state.
  const history = [...events.values()]
    .sort((a, b) => compareSeq(a.gseq, b.gseq))
    .reduce(
      (session, event) => applyEventToSession(session, hydrateReplayEvent(event, loaded)),
      freshReplaySession(action.sessionId, current),
    );
  return {
    ...state,
    sessions: {
      ...state.sessions,
      [action.sessionId]: {
        ...current,
        historyBeforeSeq: action.earlier,
        events: history.events,
        seenGseqs: history.seenGseqs,
        seenEventIds: history.seenEventIds,
        messages: history.messages,
        foldedMessageIds: history.foldedMessageIds,
      },
    },
  };
}

export function historyLoaded(state: AppState, action: ActionOf<"session.history_loaded">): AppState {
  const current = state.sessions[action.sessionId];
  if (!current?.archived) return state;
  // Pages have all arrived: replace the timeline and its dedupe indexes together.
  const loaded = loadedFinalizedText(current);
  const history = action.events.reduce(
    (session, event) => applyEventToSession(session, hydrateReplayEvent(event, loaded)),
    freshReplaySession(action.sessionId, current),
  );
  // This is an archive view, not a live stream; older events cannot change its directory status.
  return {
    ...state,
    sessions: {
      ...state.sessions,
      [action.sessionId]: {
        ...history,
        archived: true,
        activeRunId: null,
        title: current.title,
        liveBlocks: {},
        // 目录可能已同步到更新的修订号，旧快照不得让它倒退 / A newer directory revision must survive an older snapshot.
        lastSeq: laterSeq(current.lastSeq, history.lastSeq),
        lastEventGseq:
          compareSeq(current.lastEventGseq, history.lastEventGseq) > 0 ? current.lastEventGseq : history.lastEventGseq,
        pendingPermissions: [],
        baselineTier: current.baselineTier,
        activeTier: current.activeTier,
      },
    },
  };
}
