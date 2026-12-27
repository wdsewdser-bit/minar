import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import type { DurableEvent } from "../../src/types.ts";

/** Every notice that the timeline shows after these events, wherever it stands. */
export const noticesOf = (events: DurableEvent[]): string[] => {
  const shown = getSessionTimelineProjection(events);
  const inTurns = [shown.leadingNoticesByAnchor, shown.tailNoticesByAnchor].flatMap((turns) => [...turns.values()]);
  return [...inTurns.flat(), ...shown.orphanNotices, shown.pendingAutoHandoffNotice].filter((text) => text !== null);
};
