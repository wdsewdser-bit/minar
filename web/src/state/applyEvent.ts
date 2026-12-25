import { compareSeq } from "../lib/seq.ts";
import type { DurableEvent, SessionView } from "../types.ts";
import { projectEvent } from "./projectEvent.ts";

function insertSortedEvent(events: DurableEvent[], evt: DurableEvent): DurableEvent[] {
  if (events.length === 0 || compareSeq(events[events.length - 1].gseq, evt.gseq) <= 0) {
    events.push(evt);
    return events;
  }
  const next = [...events, evt];
  next.sort((a, b) => compareSeq(a.gseq, b.gseq));
  return next;
}

function partStart(event: DurableEvent): string {
  const from = event.type === "message.part" ? event.data?.coalesced_from_gseq : undefined;
  return typeof from === "string" ? from : event.gseq;
}

/** Legacy aggregate deltas can cross a cached range without enough bytes to slice it. */
export function needsPartBaseline(session: SessionView | undefined, evt: DurableEvent): boolean {
  const from = partStart(evt);
  if (!session || from === evt.gseq) return false;
  return session.events.some((old) => {
    if (old.type !== "message.part" || old.data.message_id !== evt.data.message_id) return false;
    const start = partStart(old);
    if (compareSeq(old.gseq, from) < 0 || compareSeq(start, evt.gseq) > 0) return false;
    const startOrder = compareSeq(start, from);
    const endOrder = compareSeq(old.gseq, evt.gseq);
    return (startOrder < 0 && endOrder < 0) || (startOrder > 0 && endOrder > 0);
  });
}

export function applyEventToSession(session: SessionView, evt: DurableEvent): SessionView {
  let held = session.events;
  const packed = evt.type === "message.part" && partStart(evt) !== evt.gseq;
  if (!packed && (session.seenGseqs[evt.gseq] || session.seenEventIds[evt.event_id])) return session;
  const from = partStart(evt);
  const last = held.at(-1);
  if (evt.type === "message.part" && last && compareSeq(last.gseq, from) >= 0) {
    let lo = 0;
    let hi = held.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (compareSeq(held[mid].gseq, from) < 0) lo = mid + 1;
      else hi = mid;
    }
    const replace = new Set<DurableEvent>();
    for (let i = lo; i < held.length; ++i) {
      const old = held[i];
      const start = partStart(old);
      if (compareSeq(start, evt.gseq) > 0) break;
      if (old.type !== "message.part" || old.data.message_id !== evt.data.message_id) continue;
      // A raw retry can be inside a held baseline range even without a seen ID.
      if (compareSeq(start, from) <= 0 && compareSeq(old.gseq, evt.gseq) >= 0) return session;
      // Tail/resume send original envelopes, so only legacy aggregate inputs
      // can cross an existing range. Do not discard text outside such an input.
      if (compareSeq(start, from) < 0 || compareSeq(old.gseq, evt.gseq) > 0) return session;
      replace.add(old);
    }
    if (replace.size) held = held.filter((e) => !replace.has(e));
  }

  // The log and its dedupe indexes are owned by the reducer. Appending keeps
  // their identity; replacements and out-of-order inserts get a new log.
  const size = held.length;
  const events = insertSortedEvent(held, evt);
  try {
    const next = projectEvent(session, events, evt);
    session.seenGseqs[evt.gseq] = true;
    session.seenEventIds[evt.event_id] = true;
    return next;
  } catch (error) {
    if (events === held) held.length = size;
    throw error;
  }
}
