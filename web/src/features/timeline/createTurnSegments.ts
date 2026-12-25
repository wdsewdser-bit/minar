import { type Accessor, createMemo } from "solid-js";
import { isFoldOpen } from "../../lib/foldState.ts";
import { sameList } from "../../lib/sameList.ts";
import type { DurableEvent } from "../../types.ts";
import {
  type FlowSegment,
  type GroupChildSegment,
  resolveGroupFoldKey,
  type TurnFlowOptions,
  turnFlow,
} from "./turnFlow.ts";

/** The parts of a turn in their order, each with a key that also names its fold. A key never changes while the turn
 *  streams: folds stay as the reader left them, and a step that was opened on its own does not move into a group. */
export function createTurnSegments(turn: {
  events: Accessor<DurableEvent[]>;
  running: Accessor<boolean>;
  pending: Accessor<TurnFlowOptions["pending"]>;
  /** Without durable parts there is nothing to put in order. */
  hasReply: Accessor<boolean>;
  thinkingFoldId: (messageId: string) => string;
}) {
  const liveFoldParts = new Map<string, string>();
  const liveGroupKeys = new Map<string, string>();
  const seenOutside = new Set<string>();
  const pinnedOutside = new Set<string>();

  /** The first thinking of a message keeps the fold it had while it streamed; later ones get their own. */
  const reasoningKey = (messageId: string, partKey: string, known?: Set<string>) => {
    if (!messageId) return `part:${partKey}`;
    let livePart = liveFoldParts.get(messageId);
    if (livePart === undefined || (known && !known.has(livePart))) {
      livePart = partKey;
      liveFoldParts.set(messageId, livePart);
    }
    const fold = turn.thinkingFoldId(messageId);
    return livePart === partKey ? fold : `${fold}:${partKey}`;
  };
  const stepKey = (step: GroupChildSegment, known?: Set<string>) =>
    step.kind === "tool" ? `tool:${step.callId}` : reasoningKey(step.messageId, step.key, known);
  const segmentKey = (segment: FlowSegment, known: Set<string>): string => {
    if (segment.kind === "group") {
      const calls = segment.items.flatMap((item) => (item.kind === "tool" ? [item.callId] : []));
      return resolveGroupFoldKey(calls, liveGroupKeys);
    }
    if (segment.kind === "report") return `report:${segment.callId}`;
    if (segment.kind !== "tool" && segment.kind !== "reasoning") return `part:${segment.key}`;
    const fold = stepKey(segment, known);
    seenOutside.add(fold);
    if (isFoldOpen(fold)) pinnedOutside.add(fold);
    return segment.kind === "tool" ? `part:${segment.key}` : fold;
  };

  const segments = createMemo(() => {
    if (!turn.hasReply()) return new Map<string, FlowSegment>();
    for (const fold of seenOutside) if (isFoldOpen(fold)) pinnedOutside.add(fold);
    const options: TurnFlowOptions = { liveTail: turn.running(), pending: turn.pending() };
    const plain = turnFlow(turn.events(), options);
    const known = new Set(plain.flatMap((s) => (s.kind === "group" ? s.items : [s])).map((s) => s.key));
    for (const s of plain) if (s.kind === "reasoning" && s.messageId) reasoningKey(s.messageId, s.key, known);
    const shown = pinnedOutside.size
      ? turnFlow(turn.events(), { ...options, isPinnedOutside: (step) => pinnedOutside.has(stepKey(step, known)) })
      : plain;
    return new Map(shown.map((s) => [segmentKey(s, known), s]));
  });
  const keys = createMemo(() => [...segments().keys()], [], { equals: sameList });
  return { segments, keys, reasoningKey };
}
