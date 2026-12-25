import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, LiveBlock, SessionView } from "../../src/types.ts";
import { htmlOf } from "./html.ts";

/** A session with these events and, unless the test says otherwise, one question. */
export const sessionWith = (
  events: DurableEvent[],
  messages: unknown[] = [{ message_id: "u1", role: "user", text: "check it", created_at_ms: 1 }],
) =>
  ({
    id: "s1",
    session_id: "s1",
    title: "t",
    created_at_ms: 1,
    updated_at_ms: 2,
    running: false,
    liveBlocks: {},
    events,
    messages,
  }) as unknown as SessionView;

/** The timeline of the session "s" after these events, as HTML. `live` is what streams in and is not stored yet. */
export const sessionHtml = (
  MessageList: any,
  events: DurableEvent[],
  activeRunId: string | null,
  live: LiveBlock[] = [],
) => {
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  return htmlOf(() =>
    MessageList({
      session: { ...state.sessions.s, activeRunId },
      live,
      noProvider: false,
      waiting: null,
      idleNote: null,
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
};
