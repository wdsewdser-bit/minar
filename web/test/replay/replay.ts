import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, SessionView } from "../../src/types.ts";

type StoredEvent = Omit<DurableEvent, "operation_id" | "run_id"> & {
  operation_id: string | null;
  run_id: string | null;
};

export interface ReplayFixture {
  version: 1;
  stream_id: string;
  events: StoredEvent[];
}

/** Feed the same action as the live RPC handler, without opening a connection. */
export function replaySession(fixture: ReplayFixture): SessionView {
  const { stream_id: id, events } = fixture;
  if (fixture.version !== 1 || id === "global" || !events.length) {
    throw new Error("Expected a version 1 session fixture with events");
  }
  let state = reduceState(createInitialState(), { type: "session.select", sessionId: id });
  const inputs = new Map<string, Record<string, unknown>>();
  let last = 0n;
  for (const { operation_id, run_id, ...event } of events) {
    const seq = BigInt(event.seq);
    if (event.stream_id !== id || seq <= last) throw new Error("Wrong stream or out-of-order seq");
    let { data } = event;
    if (event.type === "input.enqueued" && typeof data.message_id === "string") {
      inputs.set(data.message_id, data);
    } else if (event.type === "message.finalized" && (data.role === "user" || data.role === "system_notification")) {
      // Mirror the RPC projection from the corresponding input without reading blobs.
      const input = inputs.get(String(data.message_id));
      if (input?.role === "system_notification") {
        data = { ...data, role: input.role, text: input.text, notification: input.notification };
      } else if (input && Array.isArray(input.attachments)) {
        data = { ...data, attachments: input.attachments };
      }
    }
    state = reduceState(state, {
      type: "event.received",
      event: { ...event, data, operation_id: operation_id ?? undefined, run_id: run_id ?? undefined },
    });
    last = seq;
  }
  return state.sessions[id];
}
