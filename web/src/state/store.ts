import { batch, createComputed, createMemo, createSignal } from "solid-js";
import { $RAW, createStore, produce, unwrap } from "solid-js/store";
import type { AppState, SessionView } from "../types.ts";
import type { StateAction } from "./actions.ts";
import { nextLiveBlock } from "./liveBlocks.ts";
import { reduceState } from "./reducer.ts";
import { createInitialState } from "./selectors.ts";

/** A reducer-owned log changes by replacement or by append. Capture the length
 * separately: reading it from the old array after an append is too late. */
export function createLogMemo<T extends readonly unknown[]>(read: () => T) {
  const snapshot = createMemo(
    () => {
      const list = read();
      return { list: ((list as { [$RAW]?: T })[$RAW] ?? list) as T, length: list.length };
    },
    undefined,
    { equals: (a, b) => a?.list === b.list && a.length === b.length },
  );
  return () => snapshot().list;
}

/** A memo visits every reader whenever something upstream changes, even if its own value stays. This one leaves them
 *  alone: in a long session one event would otherwise visit tens of thousands of mounted readers. */
export function createQuiet<T>(read: () => T): () => T {
  const [value, setValue] = createSignal(undefined as T);
  createComputed(() => {
    const next = read();
    setValue(() => next);
  });
  return value;
}

const SESSION_KEYS: ReadonlyArray<keyof SessionView> = [
  "origin",
  "ultra",
  "ultraSeq",
  "subagentCount",
  "turnQuotaEnabled",
  "contextUsage",
  "contextUsageSeq",
  "selectionStatus",
  "providerClass",
  "autoTierSelection",
  "policyId",
  "workspaceId",
  "workspacePath",
  "archived",
  "lastActivityAtMs",
  "lastUserAtMs",
  "lastEventGseq",
  "session_id",
  "title",
  "baselineTier",
  "activeTier",
  "model",
  "thinking",
  "explicitModel",
  "thinkingByModel",
  "historyBeforeSeq",
  "foldedMessageIds",
  "liveBlocks",
  "messages",
  "activeRunId",
  "lastSeq",
  "pendingPermissions",
  "ledgerNotes",
  "claudeInTurnHandoff",
  "pinnedItems",
  "checkpoints",
];

const isKeyed = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

/**
 * Fine-grained SolidJS store backed by createStore.
 * Streaming deltas/snapshots mutate ONLY sessions[sid].liveBlocks[msgId] so sidebar
 * session lists (500+ sessions), TopBar, and finished message rows never recompute.
 */
export function createAppStore(initial?: AppState) {
  const [store, setStore] = createStore<AppState>(initial ?? createInitialState());

  const applySessionDiff = (sid: string, prev: SessionView | undefined, prevEventLen: number, next: SessionView) => {
    if (!prev) {
      setStore("sessions", sid, next);
      return;
    }
    if (prev === next && next.events === prev.events && next.events.length === prevEventLen) return;
    if (next.events === prev.events) {
      if (next.events.length > prevEventLen) {
        const appended = prev.events.splice(prevEventLen);
        for (let k = 0; k < appended.length; k++) {
          setStore("sessions", sid, "events", prevEventLen + k, appended[k]);
        }
      }
    } else {
      setStore("sessions", sid, "events", next.events);
    }
    // The dedupe tables hold thousands of keys and nothing on the page reads them. Replace them: merged with the old
    // table, a baseline of a restored database would still know its reused numbers and drop new events.
    if (prev.seenGseqs !== next.seenGseqs || prev.seenEventIds !== next.seenEventIds) {
      setStore(
        "sessions",
        sid,
        produce((session: SessionView) => {
          session.seenGseqs = next.seenGseqs;
          session.seenEventIds = next.seenEventIds;
        }),
      );
    }
    // The typed overloads cannot express a path of computed keys.
    const setPath = setStore as (...path: unknown[]) => void;
    for (const key of SESSION_KEYS) {
      const before = prev[key],
        after = next[key];
      if (before === after) continue;
      // setStore merges objects and never drops keys, so remove the ones the new value lost.
      if (isKeyed(before) && isKeyed(after)) {
        for (const old of Object.keys(before)) if (!(old in after)) setPath("sessions", sid, key, old, undefined);
      }
      setPath("sessions", sid, key, after);
    }
  };

  const dispatch = (action: StateAction) => {
    // Streaming output touches only the block it belongs to, so nothing else on the page runs again.
    if (action.type === "stream.snapshot") {
      const { block } = action;
      const session = unwrap(store).sessions[block.session_id];
      if (session) {
        const next = nextLiveBlock(session, block);
        if (next) setStore("sessions", block.session_id, "liveBlocks", block.message_id, next);
        return;
      }
    }

    // General path: run pure reducer on unwrapped snapshot and apply only changed paths inside batch().
    const rawPrev = unwrap(store);
    const prevEventLens = new Map<string, number>();
    for (const sid in rawPrev.sessions) {
      prevEventLens.set(sid, rawPrev.sessions[sid].events.length);
    }
    const next = reduceState(rawPrev, action);
    if (next === rawPrev) return;

    batch(() => {
      if (next.connection !== rawPrev.connection) {
        setStore("connection", next.connection);
      }
      if (next.activeSessionId !== rawPrev.activeSessionId) {
        setStore("activeSessionId", next.activeSessionId);
      }
      if (next.workspaces !== rawPrev.workspaces) {
        setStore("workspaces", next.workspaces);
      }
      if (next.quotaBuckets !== rawPrev.quotaBuckets) {
        setStore("quotaBuckets", next.quotaBuckets);
      }
      if (next.cacheTtlRemainingMs !== rawPrev.cacheTtlRemainingMs) {
        setStore("cacheTtlRemainingMs", next.cacheTtlRemainingMs);
      }
      if (next.cacheTtlObservedAtMs !== rawPrev.cacheTtlObservedAtMs) {
        setStore("cacheTtlObservedAtMs", next.cacheTtlObservedAtMs);
      }
      if (next.tiers !== rawPrev.tiers) {
        setStore("tiers", next.tiers);
      }
      if (next.availableModels !== rawPrev.availableModels) {
        setStore("availableModels", next.availableModels);
      }
      if (next.features !== rawPrev.features) {
        setStore("features", next.features);
      }
      if (next.activePreset !== rawPrev.activePreset) {
        setStore("activePreset", next.activePreset);
      }
      if (next.notices !== rawPrev.notices) {
        setStore("notices", next.notices);
      }
      if (next.sessions !== rawPrev.sessions) {
        for (const sid in rawPrev.sessions) {
          if (!(sid in next.sessions)) {
            setStore("sessions", sid, undefined as unknown as SessionView);
          }
        }
        for (const sid in next.sessions) {
          const prevSess = rawPrev.sessions[sid];
          const nextSess = next.sessions[sid];
          if (prevSess !== nextSess || (prevSess && nextSess.events.length !== (prevEventLens.get(sid) ?? 0))) {
            applySessionDiff(sid, prevSess, prevEventLens.get(sid) ?? 0, nextSess);
          }
        }
      }
    });
  };

  return { state: () => store, store, dispatch };
}
