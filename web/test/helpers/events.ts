import type { DurableEvent } from "../../src/types.ts";

/** One stored event. Its ids and its time follow from the sequence number; `fields` says what else a test needs. */
export const event = (
  seq: number | string,
  type: string,
  data: Record<string, unknown> = {},
  fields: Partial<DurableEvent> = {},
): DurableEvent => ({
  event_id: `e${seq}`,
  stream_id: "s",
  seq: String(seq),
  gseq: String(seq),
  type,
  event_version: 1,
  at_ms: Number(seq),
  data,
  ...fields,
});

/** An event of the session "sess-1" that has another place in the order of all sessions than in its own. */
export const orderedEvent = (gseq: string, seq: string, type: string, data: Record<string, unknown>): DurableEvent =>
  event(seq, type, data, { event_id: `evt-${gseq}`, gseq, stream_id: "sess-1", at_ms: 1794614400000 });
