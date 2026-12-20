import { batch, createMemo } from "solid-js";
import { createStore, unwrap } from "solid-js/store";
import { compareDecimal, createEmptySession, createInitialState, reduceState, type StateAction } from "./stateCore.ts";
import type { AppState, LiveBlock, SessionView } from "./types.ts";

export * from "./stateCore.ts";

/** A reducer-owned log changes by replacement or by append. Capture the length
 * separately: reading it from the old array after an append is too late. */
export function createLogMemo<T extends readonly unknown[]>(read: () => T) {
  const snapshot = createMemo(() => {
    const list = read();
    return { list, length: list.length };
  }, undefined, { equals: (a, b) => a?.list === b.list && a.length === b.length });
  return () => snapshot().list;
}

const SESSION_KEYS: ReadonlyArray<keyof SessionView> = [
  "origin", "ultra", "ultraSeq", "subagentCount", "turnQuotaEnabled", "contextUsage",
  "contextUsageSeq", "selectionStatus", "providerClass", "auto_tier_selection", "policyId",
  "workspaceId", "workspacePath", "archived", "lastActivityAtMs", "lastUserAtMs",
  "lastEventGseq", "session_id", "title", "baseline_tier", "active_tier", "model",
  "thinking", "explicit_model", "thinkingByModel", "historyBeforeSeq", "seenGseqs",
  "seenEventIds", "foldedMessageIds", "liveBlocks", "messages", "activeRunId", "lastSeq",
  "pendingPermissions", "ledgerNotes", "claudeInTurnHandoff", "pinnedItems", "checkpoints",
];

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
    for (const key of SESSION_KEYS) {
      if (prev[key] !== next[key]) {
        setStore("sessions", sid, key as any, next[key] as any);
      }
    }
  };

  const finalizedIdsCache = new WeakMap<readonly { message_id: string; finalized: boolean }[], Set<string>>();
  const isFinalizedMessage = (messages: readonly { message_id: string; finalized: boolean }[], messageId: string): boolean => {
    let ids = finalizedIdsCache.get(messages);
    if (!ids) {
      ids = new Set<string>();
      for (let i = 0; i < messages.length; i++) {
        if (messages[i].finalized) ids.add(messages[i].message_id);
      }
      finalizedIdsCache.set(messages, ids);
    }
    return ids.has(messageId);
  };

  const dispatch = (action: StateAction) => {
    // Fast-path streaming updates: update ONLY the active live block path.
    if (action.type === "stream.delta") {
      const d = action.delta;
      const raw = unwrap(store);
      const existing = raw.sessions[d.session_id];
      if (!existing) {
        const created = createEmptySession(d.session_id);
        const block: LiveBlock = {
          session_id: d.session_id,
          message_id: d.message_id,
          rev: d.rev,
          text: typeof d.text === "string" ? d.text : (d.delta ?? ""),
          reasoning: d.reasoning,
          role: d.role ?? "assistant",
        };
        created.liveBlocks[d.message_id] = block;
        setStore("sessions", d.session_id, created);
        return;
      }
      if (isFinalizedMessage(existing.messages, d.message_id)) return;
      const prev = existing.liveBlocks[d.message_id];
      if (prev && compareDecimal(d.rev, prev.rev) < 0) return;
      const nextText = typeof d.text === "string" ? d.text : (prev?.text ?? "") + (d.delta ?? "");
      const updated: LiveBlock = {
        session_id: d.session_id,
        message_id: d.message_id,
        rev: d.rev,
        text: nextText,
        reasoning: d.reasoning ?? prev?.reasoning,
        role: d.role ?? prev?.role ?? "assistant",
      };
      setStore("sessions", d.session_id, "liveBlocks", d.message_id, updated);
      return;
    }

    if (action.type === "stream.snapshot") {
      const b = action.block;
      const raw = unwrap(store);
      const existing = raw.sessions[b.session_id];
      if (!existing) {
        const created = createEmptySession(b.session_id);
        created.liveBlocks[b.message_id] = { ...b, role: b.role ?? "assistant" };
        setStore("sessions", b.session_id, created);
        return;
      }
      if (isFinalizedMessage(existing.messages, b.message_id)) return;
      const prev = existing.liveBlocks[b.message_id];
      if (prev && compareDecimal(b.rev, prev.rev) < 0) return;
      setStore("sessions", b.session_id, "liveBlocks", b.message_id, {
        ...prev,
        ...b,
        role: b.role ?? prev?.role ?? "assistant",
      });
      return;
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
