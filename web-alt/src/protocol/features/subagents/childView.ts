import { compareSeq } from "../../lib/seq.ts";
import { asStr } from "../../lib/text.ts";
import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { ChildNote, DurableEvent, LatestReport } from "../../types.ts";
import { isWindowSwitch } from "../timeline/windowSwitch.ts";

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
  /** Texts, thoughts, tool calls, messages of the main session and new windows, in the order in which they came. */
  events: DurableEvent[];
  /** The message at the end whose text is only its beginning. */
  deferredAssistantId?: string;
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  /** What the subagent asked the main session at the end of the round. */
  question?: string;
  modelLabel?: string;
  thinking?: string;
  lastSeq: string;
  /** Rounds before the latest resume, oldest first. */
  earlier: ChildSessionViewData[];
  /** Latest completed report across all rounds, or the latest words before a tool call if there is no report. */
  latestReport?: LatestReport;
}

/** The report that this event delivers, with its text and pictures. */
function deliveredReport({ type, data, at_ms }: DurableEvent): LatestReport | undefined {
  if (type !== "tool.state" || data?.name !== "report" || data.state !== "completed") return undefined;
  const text = (data.arguments as { text?: unknown } | undefined)?.text;
  if (typeof text !== "string" || !text.trim()) return undefined;
  return { text: text.trim(), images: Array.isArray(data.images) ? data.images : [], at_ms };
}

/** What is known about the progress of a child: its reports, and what it wrote before a tool call. */
interface Progress {
  latestReport?: LatestReport;
  /** The models of some channels have no tool for reports. */
  latestWords?: LatestReport;
  /** Text that is progress if a tool call follows, and the answer if none does. */
  said?: LatestReport;
}

function noteProgress(acc: Progress, event: DurableEvent): void {
  acc.latestReport = deliveredReport(event) ?? acc.latestReport;
  if (event.type === "message.part" && event.data?.kind === "text") {
    // The text arrives in pieces.
    const text = (acc.said?.text ?? "") + (asStr(event.data.text) ?? "");
    acc.said = { text, images: [], at_ms: event.at_ms };
  } else if (event.type === "tool.state") {
    const text = acc.said?.text.trim();
    if (acc.said && text) acc.latestWords = { ...acc.said, text };
    acc.said = undefined;
  } else if (event.type === "run.finished") {
    acc.said = undefined;
  }
}

interface ChildRoundAcc {
  taskText: string;
  /** The first message of a round is its task. The later ones are interjections and notices. */
  taskGiven: boolean;
  events: DurableEvent[];
  /** The messages, by kind of part, whose parts are in the events. */
  streamed: Set<string>;
  deferredAssistantId?: string;
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  question?: string;
  modelLabel?: string;
  thinking?: string;
  lastSeq: string;
}

/** The reason of a run that a subagent ended with a question: the server puts this before the question. */
const ASK_PREFIX = "asks_parent: ";

function createChildRoundAcc(): ChildRoundAcc {
  return {
    taskText: "",
    taskGiven: false,
    events: [],
    streamed: new Set(),
    notes: [],
    finished: false,
    lastSeq: "0",
  };
}

const partKey = (messageId: unknown, kind: unknown) => `${kind === "reasoning" ? "reasoning" : "text"}:${messageId}`;

/** An old session, or a channel that does not stream, has the text only in the whole message. It counts as one part. */
function partsOfWholeMessage(acc: ChildRoundAcc, e: DurableEvent): DurableEvent[] {
  const { message_id, reasoning, reasoning_deferred, text } = e.data;
  const streamed = (kind: string) => acc.streamed.has(partKey(message_id, kind));
  const part = (kind: string, content: unknown, more = "") =>
    typeof content === "string" && content.trim() && !streamed(kind)
      ? [{ ...e, type: "message.part", data: { message_id, kind, text: content + more } }]
      : [];
  // A thought does not come after its text.
  const thought = streamed("text") ? [] : part("reasoning", reasoning, reasoning_deferred === true ? "…" : "");
  return [...thought, ...part("text", text)];
}

function applyChildRoundEvent(acc: ChildRoundAcc, e: DurableEvent): void {
  if (e.seq && compareSeq(e.seq, acc.lastSeq) > 0) acc.lastSeq = e.seq;
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "session.created" || e.type === "run.started") {
    const tier = asStr(d.active_tier) ?? asStr(d.tier);
    const model = asStr(d.model);
    if (tier || model) acc.modelLabel = [tier, model].filter(Boolean).join(" · ");
    acc.thinking = asStr(d.thinking) ?? acc.thinking;
  } else if (e.type === "input.enqueued") {
    if (!acc.taskText && typeof d.text === "string" && d.text.trim()) acc.taskText = d.text;
  } else if (e.type === "message.finalized") {
    if (d.role === "user") {
      if (!acc.taskGiven && typeof d.text === "string" && d.text.trim()) {
        acc.taskText = d.text;
        acc.taskGiven = true;
      }
    } else if (d.role === "assistant") {
      acc.events.push(...partsOfWholeMessage(acc, e));
      const cut = d.content_deferred === true && !acc.streamed.has(partKey(d.message_id, "text"));
      acc.deferredAssistantId = cut ? asStr(d.message_id) : undefined;
      const actual = asStr(d.actual_model);
      if (actual) acc.modelLabel = actual;
    }
  } else if (e.type === "message.part") {
    acc.events.push(e);
    if (d.message_id) acc.streamed.add(partKey(d.message_id, d.kind));
  } else if (
    e.type === "tool.state" ||
    e.type === "subagent.message" ||
    e.type === "context.bridge_handoff" ||
    isWindowSwitch(e)
  ) {
    acc.events.push(e);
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
  return {
    taskText: acc.taskText,
    events: [...acc.events],
    deferredAssistantId: acc.deferredAssistantId,
    notes: [...acc.notes],
    finished: acc.finished,
    terminalStatus: acc.terminalStatus,
    terminalReason: acc.terminalReason,
    question: acc.question,
    modelLabel: acc.modelLabel,
    thinking: acc.thinking,
    lastSeq: acc.lastSeq,
    earlier: [],
  };
}

interface ChildViewAcc extends Progress {
  ended: boolean;
  earlierViews: ChildSessionViewData[];
  currentAcc: ChildRoundAcc;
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
      noteProgress(acc, e);
    },
  );
  const latest = finalizeChildRound(st.currentAcc);
  if (st.earlierViews.length > 0) latest.modelLabel ??= st.earlierViews[st.earlierViews.length - 1].modelLabel;
  return { ...latest, earlier: st.earlierViews, latestReport: st.latestReport ?? st.latestWords };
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
