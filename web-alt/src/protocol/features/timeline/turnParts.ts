import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { DurableEvent } from "../../types.ts";

/** Work before the reply: prefetching and the choice of the model tier. */
export const isPreparation = (type: string) => type.startsWith("prefetch.") || type === "tier.decision";

interface TurnParts {
  /** A new list only when an event was added to it. */
  preparation: DurableEvent[];
  hasReply: boolean;
  byCall: Map<string, DurableEvent[]>;
  /** When the first event after the preparation came. */
  startedAtMs: number | undefined;
}

const turnPartsCache = createFoldCache<TurnParts>();

/** What the parts of a turn on the page need to know about its events. */
export function turnParts(events: readonly DurableEvent[]): TurnParts {
  const state = foldEvents(
    turnPartsCache,
    16,
    events,
    (): TurnParts => ({ preparation: [], hasReply: false, byCall: new Map(), startedAtMs: undefined }),
    (st, e) => {
      if (isPreparation(e.type)) st.preparation = [...st.preparation, e];
      else st.startedAtMs ??= e.at_ms || undefined;
      if (e.type === "message.part") st.hasReply = true;
      const id = e.data?.call_id;
      if (typeof id === "string" && (e.type === "tool.state" || e.type.startsWith("subagent.")))
        st.byCall.set(id, [...(st.byCall.get(id) ?? []), e]);
    },
  );
  return { ...state };
}
