import type { AppState, QuotaBucketStatus } from "../types.ts";
import type { ActionOf, StateAction } from "./actions.ts";
import { applyEventToSession } from "./applyEvent.ts";
import { directorySynced, withoutSession } from "./directory.ts";
import { detectPreset, normalizeFeatures } from "./features.ts";
import { nextLiveBlock } from "./liveBlocks.ts";
import { createEmptySession, pushNotice } from "./selectors.ts";
import {
  commitBaseline,
  historyLoaded,
  historyPrepended,
  messageContentLoaded,
  toolContentLoaded,
} from "./sessionLog.ts";

function eventReceived(state: AppState, action: ActionOf<"event.received">): AppState {
  const evt = action.event;
  let nextState = state;

  // Global quota update
  if (evt.type === "quota.updated") {
    const qb = evt.data as unknown as QuotaBucketStatus;
    if (qb.quota_bucket_id) {
      nextState = {
        ...nextState,
        quotaBuckets: {
          ...nextState.quotaBuckets,
          [qb.quota_bucket_id]: qb,
        },
      };
    }
  }

  if (evt.type === "usage.recorded" && typeof evt.data?.cache_ttl_remaining_ms === "number") {
    nextState = {
      ...nextState,
      cacheTtlRemainingMs: evt.data.cache_ttl_remaining_ms,
      cacheTtlObservedAtMs: evt.at_ms ?? Date.now(),
    };
  }

  const sid = evt.stream_id || "global";
  if (sid === "global") {
    if (evt.type === "session.deleted" && typeof evt.data?.session_id === "string") {
      return withoutSession(nextState, evt.data.session_id);
    }
    return nextState;
  }

  const existing = nextState.sessions[sid] ?? createEmptySession(sid);
  const updatedSession = applyEventToSession(existing, evt);

  return {
    ...nextState,
    sessions: {
      ...nextState.sessions,
      [sid]: updatedSession,
    },
    activeSessionId: nextState.activeSessionId ?? (action.keepHome ? null : sid),
  };
}

function usageUpdated(state: AppState, action: ActionOf<"usage.updated">): AppState {
  const nextBuckets = { ...state.quotaBuckets };
  if (action.quotaBuckets) {
    for (const qb of action.quotaBuckets) {
      nextBuckets[qb.quota_bucket_id] = qb;
    }
  }
  return {
    ...state,
    quotaBuckets: nextBuckets,
    cacheTtlRemainingMs:
      action.cacheTtlRemainingMs !== undefined ? action.cacheTtlRemainingMs : state.cacheTtlRemainingMs,
    cacheTtlObservedAtMs: action.observedAtMs ?? Date.now(),
  };
}

export function reduceState(state: AppState, action: StateAction): AppState {
  switch (action.type) {
    case "connection.status": {
      return {
        ...state,
        connection: {
          ...state.connection,
          status: action.status,
          lastError: action.error !== undefined ? action.error : state.connection.lastError,
        },
      };
    }

    case "connection.initialized": {
      return {
        ...state,
        connection: {
          ...state.connection,
          status: "connected",
          serverInstanceId: action.serverInstanceId,
          logEpoch: action.logEpoch,
          device: action.device,
          advertisedMethods: action.advertisedMethods,
          // 重连后服务端可能已换版本，之前的“不支持”标记作废 / The server may have changed, so drop earlier marks.
          unsupportedMethods: {},
          lastError: null,
        },
      };
    }

    case "baseline.commit":
      return commitBaseline(state, action);

    case "tool.content.loaded":
      return toolContentLoaded(state, action);

    case "message.content.loaded":
      return messageContentLoaded(state, action);
    case "event.received":
      return eventReceived(state, action);

    case "stream.snapshot": {
      const { block } = action;
      const session = state.sessions[block.session_id] ?? createEmptySession(block.session_id);
      const next = nextLiveBlock(session, block);
      if (!next) return state;
      const liveBlocks = { ...session.liveBlocks, [block.message_id]: next };
      return { ...state, sessions: { ...state.sessions, [block.session_id]: { ...session, liveBlocks } } };
    }

    case "session.history_prepended":
      return historyPrepended(state, action);

    case "session.history_loaded":
      return historyLoaded(state, action);

    case "session.select": {
      return {
        ...state,
        activeSessionId: action.sessionId,
        sessions: {
          ...state.sessions,
          [action.sessionId]: state.sessions[action.sessionId] ?? createEmptySession(action.sessionId, action.title),
        },
      };
    }

    case "session.directory_synced":
      return directorySynced(state, action);

    case "session.deleted":
      return withoutSession(state, action.sessionId);

    case "capability.unsupported": {
      const notice =
        action.message ?? `${action.method}: CAPABILITY_UNSUPPORTED (服务端暂不支持 / Unavailable on server)`;
      return {
        ...state,
        connection: {
          ...state.connection,
          unsupportedMethods: {
            ...state.connection.unsupportedMethods,
            [action.method]: true,
          },
        },
        notices: action.method === "usage.get" ? state.notices : pushNotice(state.notices, notice),
      };
    }

    case "features.updated": {
      const normalized = normalizeFeatures(action.features);
      return {
        ...state,
        features: normalized,
        activePreset: action.activePreset !== undefined ? action.activePreset : detectPreset(normalized),
      };
    }

    case "tiers.updated": {
      return {
        ...state,
        tiers: action.tiers,
        availableModels: action.availableModels ?? state.availableModels,
      };
    }

    case "usage.updated":
      return usageUpdated(state, action);

    case "permission.expired": {
      return {
        ...state,
        sessions: Object.fromEntries(
          Object.entries(state.sessions).map(([id, s]) => [
            id,
            { ...s, pendingPermissions: s.pendingPermissions.filter((p) => p.permission_id !== action.permissionId) },
          ]),
        ),
        notices: pushNotice(state.notices, "这个审批已失效"),
      };
    }
    case "notice.push": {
      // 同一条提示只留一份：断线重连期间每次失败的调用都会再推一次，会刷出一整屏相同的提示。
      // One copy per message: while reconnecting every failed call pushes it again and floods the page.
      const notices = pushNotice(state.notices, action.message);
      return notices === state.notices ? state : { ...state, notices };
    }

    case "notice.clear": {
      return {
        ...state,
        notices: state.notices.filter((_, i) => i !== action.index),
      };
    }

    default:
      return state;
  }
}
