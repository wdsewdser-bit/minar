import { compareSeq } from "../../lib/seq.ts";
import { asStr } from "../../lib/text.ts";
import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { ChildNote, DurableEvent, LatestReport } from "../../types.ts";

export function restartChildPollOnDispatch(
  event: DurableEvent,
  view: { id: string; parentId?: string; loading: boolean } | undefined,
  restart: (id: string) => void,
): void {
  if (
    event.type === "subagent.started" &&
    view &&
    !view.loading &&
    view.parentId === event.stream_id &&
    view.id === event.data.child_id
  )
    restart(view.id);
}

export function mergeChildEvents(existing: readonly DurableEvent[], incoming: readonly DurableEvent[]): DurableEvent[] {
  if (incoming.length === 0) return [...existing];
  // Fast path: existing and incoming are disjoint and sorted in ascending seq order.
  if (existing.length > 0) {
    const lastExistingSeq = existing[existing.length - 1].seq ?? "0";
    if (compareSeq(incoming[0].seq, lastExistingSeq) > 0) {
      let sorted = true;
      for (let i = 1; i < incoming.length; i++) {
        if (compareSeq(incoming[i - 1].seq, incoming[i].seq) >= 0) {
          sorted = false;
          break;
        }
      }
      if (sorted) return [...existing, ...incoming];
    }
  }
  const byKey = new Map<string, DurableEvent>();
  for (const e of existing) {
    const k = e.event_id || `seq:${e.seq}`;
    byKey.set(k, e);
  }
  for (const e of incoming) {
    const k = e.event_id || `seq:${e.seq}`;
    byKey.set(k, keepChildMessageText(byKey.get(k), e));
  }
  const values = [...byKey.values()];
  for (let i = 1; i < values.length; i++) {
    if (compareSeq(values[i - 1].seq, values[i].seq) > 0) {
      return values.sort((a, b) => compareSeq(a.seq, b.seq));
    }
  }
  return values;
}

function keepChildMessageText(previous: DurableEvent | undefined, next: DurableEvent): DurableEvent {
  if (
    next.type !== "message.finalized" ||
    next.data?.content_deferred !== true ||
    previous?.type !== "message.finalized" ||
    previous.data?.content_deferred === true ||
    typeof previous.data?.text !== "string"
  )
    return next;
  return { ...next, data: { ...next.data, text: previous.data.text, content_deferred: false } };
}

export function applyChildMessageContent(
  events: readonly DurableEvent[],
  messageId: string,
  text: string,
): DurableEvent[] {
  return events.map((event) =>
    event.type === "message.finalized" && event.data?.message_id === messageId && event.data.content_deferred === true
      ? { ...event, data: { ...event.data, text, content_deferred: false } }
      : event,
  );
}

/** Merge on-demand tool content into the child view's events. */
export function applyChildToolContent(
  events: readonly DurableEvent[],
  seq: string,
  fields: Record<string, unknown>,
): DurableEvent[] {
  return events.map((event) =>
    event.type === "tool.state" && event.seq === seq && event.data?.replay_content_deferred === true
      ? { ...event, data: { ...event.data, ...fields, replay_content_deferred: false } }
      : event,
  );
}

/** Keep loaded tool content when replacing the child view's events. */
export function carryLoadedChildContent(previous: readonly DurableEvent[], next: DurableEvent[]): DurableEvent[] {
  const loaded = new Map<string, DurableEvent>();
  for (const e of previous) {
    if (
      e.event_id &&
      ((e.type === "tool.state" && e.data?.replay_content_deferred === false) ||
        (e.type === "message.finalized" && e.data?.content_deferred !== true))
    )
      loaded.set(e.event_id, e);
  }
  if (loaded.size === 0) return next;
  return next.map((e) =>
    e.type === "tool.state" && e.data?.replay_content_deferred === true
      ? (loaded.get(e.event_id) ?? e)
      : keepChildMessageText(loaded.get(e.event_id), e),
  );
}

function childNote(event: DurableEvent): ChildNote | undefined {
  const d = event.data;
  if (typeof d.content !== "string" || !d.content.trim()) return;
  return {
    seq: event.seq ?? "0",
    content: d.content,
    taskKey: typeof d.task_key === "string" ? d.task_key : undefined,
    status: typeof d.status === "string" ? d.status : undefined,
    kind: typeof d.kind === "string" ? d.kind : undefined,
  };
}

export interface ChildSessionViewData {
  taskText: string;
  toolEvents: DurableEvent[];
  reasoningText: string;
  reasoningDeferred?: boolean;
  assistantText: string;
  deferredAssistantId?: string;
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  /** What the subagent asked the main session at the end of the round. */
  question?: string;
  modelLabel?: string;
  lastSeq: string;
  /** Rounds before the latest resume, oldest first. */
  earlier: ChildSessionViewData[];
  /** Latest completed report across all rounds. */
  latestReport?: LatestReport;
}

/** The report that this event delivers, with its text and pictures. */
function deliveredReport({ type, data, at_ms }: DurableEvent): LatestReport | undefined {
  if (type !== "tool.state" || data?.name !== "report" || data.state !== "completed") return undefined;
  const text = (data.arguments as { text?: unknown } | undefined)?.text;
  if (typeof text !== "string" || !text.trim()) return undefined;
  return { text: text.trim(), images: Array.isArray(data.images) ? data.images : [], at_ms };
}

interface ChildRoundAcc {
  taskText: string;
  /** The first message of a round is its task. The later ones are interjections and notices. */
  taskGiven: boolean;
  toolEvents: DurableEvent[];
  partText: string;
  messageParts: Map<string, string>;
  deferredAssistantId?: string;
  partReasoning: string;
  finalizedAssistant: string;
  finalizedReasoning: string;
  finalizedReasoningDeferred: boolean;
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  question?: string;
  modelLabel?: string;
  lastSeq: string;
}

/** The reason of a run that a subagent ended with a question: the server puts this before the question. */
const ASK_PREFIX = "asks_parent: ";

function createChildRoundAcc(): ChildRoundAcc {
  return {
    taskText: "",
    taskGiven: false,
    toolEvents: [],
    partText: "",
    messageParts: new Map(),
    partReasoning: "",
    finalizedAssistant: "",
    finalizedReasoning: "",
    finalizedReasoningDeferred: false,
    notes: [],
    finished: false,
    lastSeq: "0",
  };
}

function applyChildRoundEvent(acc: ChildRoundAcc, e: DurableEvent): void {
  if (e.seq && compareSeq(e.seq, acc.lastSeq) > 0) acc.lastSeq = e.seq;
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "session.created" || e.type === "run.started") {
    const tier = asStr(d.active_tier) ?? asStr(d.tier);
    const model = asStr(d.model);
    if (tier || model) acc.modelLabel = [tier, model].filter(Boolean).join(" · ");
  } else if (e.type === "input.enqueued") {
    if (!acc.taskText && typeof d.text === "string" && d.text.trim()) acc.taskText = d.text;
  } else if (e.type === "message.finalized") {
    if (d.role === "user") {
      if (!acc.taskGiven && typeof d.text === "string" && d.text.trim()) {
        acc.taskText = d.text;
        acc.taskGiven = true;
      }
    } else if (d.role === "assistant") {
      const id = asStr(d.message_id);
      acc.deferredAssistantId = d.content_deferred === true ? id : undefined;
      if (typeof d.text === "string") {
        const streamed = id ? acc.messageParts.get(id) : undefined;
        acc.finalizedAssistant = d.content_deferred === true && streamed?.startsWith(d.text) ? streamed : d.text;
      }
      if (id) acc.messageParts.delete(id);
      if (typeof d.reasoning === "string" && d.reasoning.trim()) acc.finalizedReasoning = d.reasoning;
      if (d.reasoning_deferred !== undefined) acc.finalizedReasoningDeferred = d.reasoning_deferred === true;
      const actual = asStr(d.actual_model);
      if (actual) acc.modelLabel = actual;
    }
  } else if (e.type === "message.part") {
    if (typeof d.text === "string") {
      if (d.kind === "reasoning") acc.partReasoning += d.text;
      else {
        acc.partText += d.text;
        const id = asStr(d.message_id);
        if (id) acc.messageParts.set(id, (acc.messageParts.get(id) ?? "") + d.text);
      }
    }
  } else if (e.type === "tool.state" || e.type === "subagent.message") {
    acc.toolEvents.push(e);
  } else if (e.type === "note.recorded") {
    const note = childNote(e);
    if (note) acc.notes.push(note);
  } else if (e.type === "error.recorded") {
    const msg = asStr(d.message_key) ?? asStr(d.message);
    if (msg) acc.terminalReason = msg;
  } else if (e.type === "run.finished") {
    acc.finished = true;
    acc.terminalStatus = asStr(d.status) ?? acc.terminalStatus;
    const reason = asStr(d.reason);
    if (reason?.startsWith(ASK_PREFIX)) {
      acc.terminalStatus = "waiting";
      acc.question = reason.slice(ASK_PREFIX.length);
    } else if (reason && !acc.terminalReason && reason !== "completed" && reason !== "succeeded") {
      acc.terminalReason = reason;
    }
  }
}

function finalizeChildRound(acc: ChildRoundAcc): ChildSessionViewData {
  const settledTools = acc.finished
    ? acc.toolEvents.map((e) =>
        (e.data?.state ?? "running") === "running" ? { ...e, data: { ...e.data, state: "interrupted" } } : e,
      )
    : [...acc.toolEvents];
  return {
    taskText: acc.taskText,
    toolEvents: settledTools,
    reasoningText: acc.finalizedReasoning || acc.partReasoning,
    reasoningDeferred: acc.finalizedReasoningDeferred || undefined,
    assistantText: acc.finalizedAssistant || acc.partText,
    deferredAssistantId: acc.deferredAssistantId,
    notes: [...acc.notes],
    finished: acc.finished,
    terminalStatus: acc.terminalStatus,
    terminalReason: acc.terminalReason,
    question: acc.question,
    modelLabel: acc.modelLabel,
    lastSeq: acc.lastSeq,
    earlier: [],
  };
}

interface ChildViewAcc {
  ended: boolean;
  earlierViews: ChildSessionViewData[];
  currentAcc: ChildRoundAcc;
  latestReport: LatestReport | undefined;
}

const childViewCache = createFoldCache<ChildViewAcc>();

export function buildChildSessionView(events: readonly DurableEvent[]): ChildSessionViewData {
  const st = foldEvents(
    childViewCache,
    2,
    events,
    (): ChildViewAcc => ({
      ended: false,
      earlierViews: [],
      currentAcc: createChildRoundAcc(),
      latestReport: undefined,
    }),
    (acc, e) => {
      // Each resume opens with a new task after a finished run. The view describes the latest round.
      const opens =
        e.type === "run.started" ||
        e.type === "input.enqueued" ||
        (e.type === "message.finalized" && e.data?.role === "user");
      if (acc.ended && opens) {
        const sealed = finalizeChildRound(acc.currentAcc);
        if (acc.earlierViews.length > 0) sealed.modelLabel ??= acc.earlierViews[acc.earlierViews.length - 1].modelLabel;
        acc.earlierViews.push(sealed);
        acc.currentAcc = createChildRoundAcc();
        acc.ended = false;
      }
      applyChildRoundEvent(acc.currentAcc, e);
      if (e.type === "run.finished") acc.ended = true;
      acc.latestReport = deliveredReport(e) ?? acc.latestReport;
    },
  );
  const latest = finalizeChildRound(st.currentAcc);
  if (st.earlierViews.length > 0) latest.modelLabel ??= st.earlierViews[st.earlierViews.length - 1].modelLabel;
  return { ...latest, earlier: st.earlierViews, latestReport: st.latestReport };
}

/** State of the child session dialog. */
export interface ChildViewState {
  id: string;
  parentId?: string;
  loading: boolean;
  loadingMore?: boolean;
  events: DurableEvent[];
  error?: string;
}

/**
 * Open or refresh a child session. Content already shown for the same child stays and is only marked as
 * loading more; clearing first would leave nothing when the read fails.
 */
export function childViewOpening(previous: ChildViewState | undefined, id: string, parentId?: string): ChildViewState {
  if (previous?.id === id && previous.events.length > 0)
    return { id, parentId, loading: false, loadingMore: true, events: previous.events };
  return { id, parentId, loading: true, events: [] };
}

/** A failed read keeps what is shown and records the error. */
export function childViewLoadFailed(
  previous: ChildViewState | undefined,
  id: string,
  parentId: string | undefined,
  error: string,
): ChildViewState {
  return { id, parentId, loading: false, events: previous?.id === id ? previous.events : [], error };
}
