import { batch, createComputed, createMemo, createSignal } from "solid-js";
import { $RAW, createStore, unwrap } from "solid-js/store";
import { compareDecimal, createEmptySession, createInitialState, reduceState, type StateAction } from "./stateCore.ts";
import type { AppState, SessionLiveBlock, SessionView } from "./types.ts";

export * from "./stateCore.ts";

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
  "auto_tier_selection",
  "policyId",
  "workspaceId",
  "workspacePath",
  "archived",
  "lastActivityAtMs",
  "lastUserAtMs",
  "lastEventGseq",
  "session_id",
  "title",
  "baseline_tier",
  "active_tier",
  "model",
  "thinking",
  "explicit_model",
  "thinkingByModel",
  "historyBeforeSeq",
  "seenGseqs",
  "seenEventIds",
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
    // The typed overloads cannot express a path of computed keys.
    const setPath = setStore as (...path: unknown[]) => void;
    for (const key of SESSION_KEYS) {
      const before = prev[key],
        after = next[key];
      if (before === after) continue;
      // setStore 对对象只合并、不删旧键，先清掉新值里没有的键。去重表有上万个键，多留无害，不逐个比对。
      // setStore merges objects and never drops keys, so remove the ones the new value lost. The dedupe tables are huge and safe to over-keep.
      if (key !== "seenGseqs" && key !== "seenEventIds" && isKeyed(before) && isKeyed(after)) {
        for (const old of Object.keys(before)) if (!(old in after)) setPath("sessions", sid, key, old, undefined);
      }
      setPath("sessions", sid, key, after);
    }
  };

  const finalizedIdsCache = new WeakMap<readonly { message_id: string; finalized: boolean }[], Set<string>>();
  const isFinalizedMessage = (
    messages: readonly { message_id: string; finalized: boolean }[],
    messageId: string,
  ): boolean => {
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
        const text = typeof d.text === "string" ? d.text : (d.delta ?? "");
        const hasContent = text.length > 0 || (d.reasoning ?? "").length > 0;
        const block: SessionLiveBlock = {
          session_id: d.session_id,
          message_id: d.message_id,
          rev: d.rev,
          text,
          reasoning: d.reasoning,
          role: d.role ?? "assistant",
          lastEventSeq: hasContent ? created.lastSeq : undefined,
        };
        created.liveBlocks[d.message_id] = block;
        setStore("sessions", d.session_id, created);
        return;
      }
      if (isFinalizedMessage(existing.messages, d.message_id)) return;
      const prev = existing.liveBlocks[d.message_id];
      if (prev && compareDecimal(d.rev, prev.rev) < 0) return;
      const nextText = typeof d.text === "string" ? d.text : (prev?.text ?? "") + (d.delta ?? "");
      const nextReasoning = d.reasoning ?? prev?.reasoning;
      const changed =
        !prev ||
        compareDecimal(d.rev, prev.rev) > 0 ||
        prev.text !== nextText ||
        (d.reasoning !== undefined && d.reasoning !== prev.reasoning);
      const hasContent = nextText.length > 0 || (nextReasoning ?? "").length > 0;
      const updated: SessionLiveBlock = {
        session_id: d.session_id,
        message_id: d.message_id,
        rev: d.rev,
        text: nextText,
        reasoning: nextReasoning,
        role: d.role ?? prev?.role ?? "assistant",
        lastEventSeq: changed && hasContent ? existing.lastSeq : prev?.lastEventSeq,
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
        const hasContent = b.text.length > 0 || (b.reasoning ?? "").length > 0;
        created.liveBlocks[b.message_id] = {
          ...b,
          role: b.role ?? "assistant",
          lastEventSeq: hasContent ? created.lastSeq : undefined,
        };
        setStore("sessions", b.session_id, created);
        return;
      }
      if (isFinalizedMessage(existing.messages, b.message_id)) return;
      const prev = existing.liveBlocks[b.message_id];
      if (prev && compareDecimal(b.rev, prev.rev) < 0) return;
      const nextReasoning = b.reasoning ?? prev?.reasoning;
      const changed =
        !prev ||
        compareDecimal(b.rev, prev.rev) > 0 ||
        b.text !== prev.text ||
        (b.reasoning !== undefined && b.reasoning !== prev.reasoning);
      const hasContent = b.text.length > 0 || (nextReasoning ?? "").length > 0;
      setStore("sessions", b.session_id, "liveBlocks", b.message_id, {
        ...prev,
        ...b,
        role: b.role ?? prev?.role ?? "assistant",
        lastEventSeq: changed && hasContent ? existing.lastSeq : prev?.lastEventSeq,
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
