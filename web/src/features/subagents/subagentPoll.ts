import { asStr } from "../../lib/text.ts";
import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { DurableEvent, SubagentItem } from "../../types.ts";
import { childAction, subagentEventState } from "../timeline/toolCalls.ts";

interface SubagentEventsIndex {
  calls: Map<string, Record<string, unknown>>;
  startedAtByCall: Map<string, number>;
  cards: Record<string, unknown>[];
  dirtyCards: boolean;
}

const subagentIndexCache = createFoldCache<SubagentEventsIndex>();

function getSubagentEventsIndex(events: readonly DurableEvent[]): {
  cards: Record<string, unknown>[];
  startedAtByCall: Map<string, number>;
} {
  const st = foldEvents(
    subagentIndexCache,
    4,
    events,
    (): SubagentEventsIndex => ({
      calls: new Map(),
      startedAtByCall: new Map(),
      cards: [],
      dirtyCards: false,
    }),
    (idx, e) => {
      const et = e.type;
      if (et !== "tool.state" && et !== "subagent.started" && et !== "subagent.completed" && et !== "subagent.failed") {
        return;
      }
      const cid = asStr(e.data?.call_id);
      if (cid) {
        if (
          typeof e.at_ms === "number" &&
          (et === "subagent.started" ||
            (et === "tool.state" && e.data?.name === "subagent" && e.data?.state === "running"))
        ) {
          if (!idx.startedAtByCall.has(cid)) idx.startedAtByCall.set(cid, e.at_ms);
        }
        const previous = idx.calls.get(cid) ?? {};
        idx.calls.set(cid, { ...previous, ...e.data, ...subagentEventState(previous, e) });
        idx.dirtyCards = true;
      }
    },
  );
  if (st.dirtyCards) {
    const latest = new Map<unknown, Record<string, unknown>>();
    for (const [callId, card] of st.calls) {
      if (card.name !== "subagent" || childAction(card)) continue;
      const key = asStr(card.child_id) ?? callId;
      latest.delete(key);
      latest.set(key, card);
    }
    st.cards = [...latest.values()];
    st.dirtyCards = false;
  }
  return { cards: st.cards, startedAtByCall: st.startedAtByCall };
}

export function mergeSubagentItems(
  serverItems: readonly SubagentItem[],
  sessionEvents: readonly DurableEvent[],
  idle: boolean,
): SubagentItem[] {
  const byKey = new Map<string, SubagentItem>();
  const keyOrder: string[] = [];
  const callToKey = new Map<string, string>();

  for (const raw of serverItems) {
    const key = raw.child_id || raw.call_id || "";
    if (!key) continue;
    const item: SubagentItem = { ...raw, child_session: raw.child_session !== false };
    byKey.set(key, item);
    keyOrder.push(key);
    if (item.call_id) callToKey.set(item.call_id, key);
  }

  const { cards, startedAtByCall } = getSubagentEventsIndex(sessionEvents);

  for (const card of cards) {
    const callId = asStr(card.call_id);
    const childId = asStr(card.child_id);
    const mappedKey =
      (childId && byKey.has(childId) ? childId : undefined) ??
      (callId ? callToKey.get(callId) : undefined) ??
      childId ??
      callId;
    if (!mappedKey) continue;

    let existing = byKey.get(mappedKey);
    if (existing?.call_id && callId && existing.call_id !== callId) {
      const cardStart = startedAtByCall.get(callId);
      // Ignores events older than the call the server has on record: the time and error of an old call must not
      // reach a new one.
      if (cardStart !== undefined && cardStart < (existing.started_at_ms ?? 0)) continue;
      existing = {
        ...existing,
        state: "running",
        started_at_ms: undefined,
        finished_at_ms: undefined,
        duration_ms: undefined,
        error: undefined,
        timed_out: undefined,
        partial: undefined,
        thinking: undefined,
      };
    }
    const cardState = String(card.state ?? "running");
    const mergedState =
      existing && existing.state !== "running" && cardState === "running" ? existing.state : cardState;
    const merged: SubagentItem = {
      child_id: childId ?? existing?.child_id ?? "",
      name: asStr(card.subagent_name) ?? existing?.name,
      task_summary: asStr(card.task_summary) ?? existing?.task_summary,
      call_id: callId ?? existing?.call_id,
      child_session: card.child_session === true || existing?.child_session === true,
      state: mergedState,
      background: typeof card.background === "boolean" ? card.background : existing?.background,
      tier: asStr(card.tier) ?? existing?.tier,
      provider: asStr(card.provider) ?? existing?.provider,
      model: asStr(card.model) ?? existing?.model,
      actual_model: asStr(card.actual_model) ?? existing?.actual_model,
      thinking: asStr(card.thinking) ?? existing?.thinking,
      trigger: asStr(card.trigger) ?? existing?.trigger,
      trigger_reason: asStr(card.trigger_reason) ?? existing?.trigger_reason,
      brief: asStr(card.brief) ?? existing?.brief,
      readonly: typeof card.readonly === "boolean" ? card.readonly : existing?.readonly,
      automatic: typeof card.automatic === "boolean" ? card.automatic : existing?.automatic,
      started_at_ms:
        existing?.started_at_ms ??
        (callId ? startedAtByCall.get(callId) : undefined) ??
        (typeof card.started_at_ms === "number" ? card.started_at_ms : undefined),
      finished_at_ms: existing?.finished_at_ms,
      duration_ms: typeof card.duration_ms === "number" ? card.duration_ms : existing?.duration_ms,
      timed_out: typeof card.timed_out === "boolean" ? card.timed_out : existing?.timed_out,
      partial: typeof card.partial === "boolean" ? card.partial : existing?.partial,
      error: asStr(card.error) ?? existing?.error,
      latest_report: existing?.latest_report,
    };
    if (!byKey.has(mappedKey)) keyOrder.push(mappedKey);
    byKey.set(mappedKey, merged);
    if (merged.call_id) callToKey.set(merged.call_id, mappedKey);
  }

  const list = keyOrder.map((k) => {
    const item = byKey.get(k)!;
    return idle && !item.background && item.state === "running" ? { ...item, state: "interrupted" } : item;
  });
  return list.sort((a, b) => (b.started_at_ms ?? 0) - (a.started_at_ms ?? 0));
}

/** What to read regularly. An open board shows costs, which can change even when no subagent runs. */
export function subagentPanelPoll(boardOpen: boolean, running: boolean): "board" | "items" | undefined {
  return boardOpen ? "board" : running ? "items" : undefined;
}

/** Board reads follow committed parent-stream changes, including when no job is running. */
export function boardChanged(type: string) {
  return (
    type === "team.changed" ||
    type === "subagent.started" ||
    type === "subagent.completed" ||
    type === "subagent.failed"
  );
}

export class SubagentRefreshGate {
  private readonly inFlight = new Set<string>();
  private readonly pendingBoard = new Set<string>();
  tryEnter(sessionId: string, includeBoard = false): boolean {
    if (!sessionId) return false;
    if (this.inFlight.has(sessionId)) {
      // A final board event can arrive while the previous read is in flight, after the workers stop.
      if (includeBoard) this.pendingBoard.add(sessionId);
      return false;
    }
    this.inFlight.add(sessionId);
    return true;
  }
  leave(sessionId: string): boolean {
    this.inFlight.delete(sessionId);
    return this.pendingBoard.delete(sessionId);
  }
}
