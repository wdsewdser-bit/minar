import { compareSeq } from "../../lib/seq.ts";
import type { DurableEvent } from "../../types.ts";
import { getSessionTimelineProjection } from "./projection.ts";

/** A message that starts a turn or steers one. */
export const isTurnInput = (m: { role?: string }) => m.role === "user" || m.role === "system_notification";

/** Moves a late-finalized message of an earlier run back before the next turn's input, so it is not owned by the newer turn. */
export function orderMessagesByRun<M extends { message_id: string; role?: string; run_id?: string; seq?: string }>(
  messages: M[],
  events: readonly DurableEvent[],
  inputRuns: Map<string, string>,
): M[] {
  if (messages.length < 2 || inputRuns.size === 0) return messages;
  const starts = getSessionTimelineProjection(events).runStarts;
  if (starts.size === 0) return messages;
  const inputs: Array<{ idx: number; seq: string; runId: string }> = [];
  let monotonic = true;
  let moveCount = 0;
  const beforeIdx = new Map<number, M[]>();
  const movedIndices = new Set<number>();
  for (let i = 0; i < messages.length; i++) {
    const m = messages[i];
    const isInputRole = isTurnInput(m);
    const mappedRun = isInputRole ? inputRuns.get(m.message_id) : undefined;
    if (mappedRun !== undefined) {
      if (m.seq) {
        if (inputs.length > 0 && compareSeq(m.seq, inputs[inputs.length - 1].seq) < 0) monotonic = false;
        inputs.push({ idx: i, seq: m.seq, runId: mappedRun });
      }
      continue;
    }
    // Late user rows move only when they are not a mapped input here.
    const late = m.role === "assistant" || m.role === "tool" || isInputRole;
    if (!late || !m.run_id || inputs.length === 0) continue;
    const start = starts.get(m.run_id);
    if (!start) continue;
    let targetIdx = -1;
    if (monotonic) {
      let lo = 0;
      let hi = inputs.length;
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        if (compareSeq(inputs[mid].seq, start) <= 0) lo = mid + 1;
        else hi = mid;
      }
      while (lo < inputs.length && inputs[lo].runId === m.run_id) lo++;
      if (lo < inputs.length) targetIdx = inputs[lo].idx;
    } else {
      for (let k = 0; k < inputs.length; k++) {
        if (compareSeq(inputs[k].seq, start) > 0 && inputs[k].runId !== m.run_id) {
          targetIdx = inputs[k].idx;
          break;
        }
      }
    }
    if (targetIdx >= 0) {
      movedIndices.add(i);
      let bucket = beforeIdx.get(targetIdx);
      if (!bucket) {
        bucket = [];
        beforeIdx.set(targetIdx, bucket);
      }
      bucket.push(m);
      moveCount++;
    }
  }
  if (moveCount === 0) return messages;
  const out: M[] = [];
  for (let i = 0; i < messages.length; i++) {
    const inserted = beforeIdx.get(i);
    if (inserted) {
      for (let k = 0; k < inserted.length; k++) out.push(inserted[k]);
    }
    if (!movedIndices.has(i)) out.push(messages[i]);
  }
  return out;
}
