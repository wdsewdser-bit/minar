import type { ActionOf } from "../../src/state/actions.ts";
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

/** An event of the run "r1". */
export const runEvent = (seq: number, type: string, data: Record<string, unknown>, run_id = "r1"): DurableEvent =>
  event(seq, type, data, { run_id });

/** An event of the session "s1". */
export const s1Event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent =>
  event(seq, type, data, { stream_id: "s1" });

/** An event of any session. */
export const streamEvent = (seq: number, stream_id: string, type: string, data?: Record<string, unknown>) =>
  event(seq, type, data, { stream_id });

/** An event of the session "sess-1" that has another place in the order of all sessions than in its own. */
export const orderedEvent = (
  gseq: string,
  seq: string,
  type: string,
  data: Record<string, unknown>,
  fields?: Partial<DurableEvent>,
): DurableEvent =>
  event(seq, type, data, {
    event_id: `evt-${gseq}`,
    gseq,
    stream_id: "sess-1",
    at_ms: 1_794_614_400_000,
    ...fields,
  });

let last = 0;

/** The next event in line, a millisecond after the one before. */
export const nextEvent = (
  type: string,
  data: Record<string, unknown>,
  run_id?: string,
  at_ms = 1000 + last,
): DurableEvent => event(++last, type, data, { run_id, at_ms });

/** Starts the line of `nextEvent` again. */
export const restartEvents = () => {
  last = 0;
};

/** The baseline of the session "s1", as the socket hands it to the state. */
export const baselineCommit = (timeline: DurableEvent[]): ActionOf<"baseline.commit"> => ({
  type: "baseline.commit",
  logEpoch: "epoch",
  baseline: {
    subscriptionKey: "k",
    cutGseq: "99",
    timeline,
    liveBlocks: [],
    sessionIds: ["s1"],
  },
});
