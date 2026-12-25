import { t } from "../../i18n/translate.ts";
import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import {
  blockerSummary,
  eventNoticeMessage,
  NOTICE_LIMIT,
  SAFETY_RETRY_CODES,
  safetyBlockReason,
} from "../../state/selectors.ts";
import type { DurableEvent, TurnUsageSummary } from "../../types.ts";
import type { SessionWindow } from "../usage/contextUsage.ts";
import { parseTurnUsage } from "../usage/turnUsage.ts";
import { type InputDelivery, stepInputDelivery } from "./inputDelivery.ts";
import { createTurnOrder, joinTurn, leaveOver, queueInput, startTurn, type TurnOrder } from "./messageOrder.ts";
import { isQuotaWrapFinish } from "./turnFlow.ts";
import { isWindowSwitch, nextWindow } from "./windowSwitch.ts";

export interface SessionTimelineProjection {
  window: SessionWindow;
  /** Events by the message they are shown under: an input that a run takes splits its display, not the ownership. */
  byAnchor: Map<string, DurableEvent[]>;
  runOwners: Map<string, string>;
  firstPartAnchor: Map<string, string>;
  runningAnchorByRun: Map<string, string>;
  /** The model that answers under each message, as the start of its run names it. */
  modelByAnchor: Map<string, string>;
  /** The run each tool call belongs to; tool.state carries no run id, so it is the run open when it appeared. */
  callRuns: Map<string, string>;
  /** Tool calls handed to the background, with their job's latest state. */
  backgroundCalls: Map<string, string>;
  /** What a background job works on, in the words of its call. By job id. */
  jobTitles: Map<string, string>;
  runIdsByUserTurn: Map<string, string>;
  order: TurnOrder;
  inputDelivery: Map<string, InputDelivery>;
  dismissedQuotaMessages: Set<string>;
  turnUsages: Map<string, TurnUsageSummary>;
  quotaTerminal: Map<string, DurableEvent>;
  quotaStarts: Map<string, DurableEvent>;
  quotaDefaultBox: { value: Map<string, string[]> | null };
  partTurns: Set<string>;
  partMessageIds: Set<string>;
  partOffsets: Map<string, { text: number; reasoning: number; textStep?: unknown; step?: unknown; anchor: string }>;
  /** Backend notices by the turn they belong to, so they show there and not at the top of the history. */
  /** Notices of a running turn, shown above its flow, so they do not trail behind the tool output. */
  leadingNoticesByAnchor: Map<string, string[]>;
  /** Terminal turn failure notices shown after turn-flow. */
  tailNoticesByAnchor: Map<string, string[]>;
  /** The report of a background result failed in the turn of `anchor`; the session tries it again at this time. */
  nextTry: { anchor: string; atMs: number } | undefined;
  /** Session-level notices not tied to any loaded turn. */
  orphanNotices: string[];
  /** The countdown to an automatic handoff; it goes when a message is sent or the handoff is cancelled. */
  pendingAutoHandoffNotice: string | null;
}

/** Where a call is shown, and what it said it was for. */
interface PlacedCall {
  owner: string;
  anchor: string;
  title: string | undefined;
}

interface ProjectionAcc extends SessionTimelineProjection {
  inputs: Map<string, string>;
  calls: Map<string, PlacedCall>;
  latestCallById: Map<string, PlacedCall>;
  /** Runs that handed a tool to the background. */
  backgroundRuns: Set<string>;
  owner: string;
  openRun: string | undefined;
  openModel: string | undefined;
  /** The message that the output of the open run is shown under: its input, or what came into the run since then. */
  runAnchor: string | undefined;
  textPart: { messageId: unknown; anchor: string } | undefined;
  pendingAutoHandoff: DurableEvent | undefined;
}

function createProjectionAcc(events: readonly DurableEvent[]): ProjectionAcc {
  const dismissed = events.map(dismissedQuotaMessage).filter((id) => id !== undefined);
  return {
    window: { number: 1, fromStart: false },
    byAnchor: new Map(),
    runOwners: new Map(),
    firstPartAnchor: new Map(),
    runningAnchorByRun: new Map(),
    modelByAnchor: new Map(),
    callRuns: new Map(),
    backgroundCalls: new Map(),
    jobTitles: new Map(),
    runIdsByUserTurn: new Map(),
    order: createTurnOrder(),
    inputDelivery: new Map(),
    dismissedQuotaMessages: new Set(dismissed),
    turnUsages: new Map(),
    quotaTerminal: new Map(),
    quotaStarts: new Map(),
    quotaDefaultBox: { value: new Map() },
    partTurns: new Set(),
    partMessageIds: new Set(),
    partOffsets: new Map(),
    leadingNoticesByAnchor: new Map(),
    tailNoticesByAnchor: new Map(),
    nextTry: undefined,
    orphanNotices: [],
    pendingAutoHandoffNotice: null,
    inputs: new Map(),
    calls: new Map(),
    latestCallById: new Map(),
    backgroundRuns: new Set(),
    owner: "",
    openRun: undefined,
    openModel: undefined,
    runAnchor: undefined,
    textPart: undefined,
    pendingAutoHandoff: undefined,
  };
}

function dismissedQuotaMessage(e: DurableEvent): string | undefined {
  return e.type === "input.cancelled" &&
    (e.data?.reason === "quota_account_switched" || e.data?.reason === "subagent_already_read") &&
    typeof e.data.message_id === "string"
    ? e.data.message_id
    : undefined;
}

const TURN_WORK =
  /^(prefetch\.|subagent\.|(tool\.state|message\.part|tier\.decision|context\.activated|context\.bridge_handoff)$)/;

/** The events a turn is drawn from: its work, and the few ends and warnings that stand between the work. */
function isTurnEvent(e: DurableEvent, d: DurableEvent["data"]): boolean {
  if (TURN_WORK.test(e.type) || isQuotaWrapFinish(e)) return true;
  if (e.type === "run.finished")
    return d.status === "failed" && !!(blockerSummary(d.reason) || safetyBlockReason(d.reason));
  return e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(d.code ?? ""));
}

function stepUsage(st: ProjectionAcc, e: DurableEvent, runId: string | undefined): void {
  if (e.type === "run.finished" && runId) {
    const usage = parseTurnUsage(e.data);
    if (usage) st.turnUsages.set(runId, usage);
  }
  if (!e.run_id || (e.type !== "run.finished" && e.type !== "run.quota.started")) return;
  (e.type === "run.finished" ? st.quotaTerminal : st.quotaStarts).set(e.run_id, e);
  st.quotaDefaultBox.value = null;
}

/** A window switch is announced some seconds ahead. A message, or the next run, takes the announcement back. */
function stepAutoHandoff(st: ProjectionAcc, e: DurableEvent, d: DurableEvent["data"]): void {
  if (e.type === "context.bridge_auto_handoff_planned") {
    st.pendingAutoHandoff = e;
    st.pendingAutoHandoffNotice = String(d.message ?? t("A new window starts. A message within 5 seconds stops it."));
    return;
  }
  if (!st.pendingAutoHandoff) return;
  const cancelled = e.type === "context.bridge_auto_handoff_cancelled" && e.run_id === st.pendingAutoHandoff.run_id;
  if (!cancelled && e.type !== "input.enqueued" && e.type !== "run.started") return;
  st.pendingAutoHandoff = undefined;
  st.pendingAutoHandoffNotice = null;
}

function stepInput(st: ProjectionAcc, d: DurableEvent["data"]): void {
  st.owner = String(d.message_id ?? d.input_id ?? "");
  if (typeof d.input_id === "string") st.inputs.set(d.input_id, st.owner);
  if (st.owner) queueInput(st.order, st.owner);
}

/** An input that waited has come into the open run, or will not come into any. */
function stepInputEnd(st: ProjectionAcc, e: DurableEvent, d: DurableEvent["data"]): void {
  const id = st.inputs.get(String(d.input_id)) ?? (typeof d.message_id === "string" ? d.message_id : undefined);
  if (!id) return;
  if (e.type !== "input.delivered") leaveOver(st.order, id);
  else if (d.effective_at === "next_step" && st.openRun) {
    joinTurn(st.order, id);
    st.runAnchor = id;
    st.textPart = undefined;
    if (st.openModel) st.modelByAnchor.set(id, st.openModel);
  }
}

function stepRunStart(st: ProjectionAcc, d: DurableEvent["data"], runId: string | undefined): void {
  const ids = Array.isArray(d.input_ids) ? d.input_ids.map(String) : [];
  const owner = ids.map((id) => st.inputs.get(id)).find(Boolean) ?? st.owner;
  st.openRun = runId;
  st.openModel = typeof d.model === "string" ? d.model : undefined;
  st.runAnchor = owner || undefined;
  st.textPart = undefined;
  if (runId) startTurn(st.order, runId, owner);
  // The next try takes the place of the one that failed.
  if (st.nextTry?.anchor === owner) st.tailNoticesByAnchor.delete(owner);
  st.nextTry = undefined;
  if (!runId || !owner) return;
  st.runOwners.set(runId, owner);
  st.runIdsByUserTurn.set(owner, runId);
  if (st.openModel) st.modelByAnchor.set(owner, st.openModel);
}

/** Puts the notice of an event with its turn: before the work, or after the reply when it is about the end. */
function stepNotice(st: ProjectionAcc, e: DurableEvent, d: DurableEvent["data"], runId: string | undefined): void {
  const notice = eventNoticeMessage(e);
  if (notice === null) return;
  const anchor = (runId ? st.runOwners.get(runId) : undefined) ?? st.runAnchor ?? st.owner;
  if (!anchor) {
    // A new array: the page reads this one through a memo, which compares by identity.
    if (!st.orphanNotices.includes(notice)) st.orphanNotices = [...st.orphanNotices, notice].slice(-NOTICE_LIMIT);
    return;
  }
  const afterReply =
    e.type === "run.finished" || e.type === "context.bridge_auto_handoff_skipped" || d.code === "TURN_PERSIST_SKIPPED";
  const byAnchor = afterReply ? st.tailNoticesByAnchor : st.leadingNoticesByAnchor;
  const known = byAnchor.get(anchor);
  if (!known) byAnchor.set(anchor, [notice]);
  else if (!known.includes(notice)) known.push(notice);
  if (typeof d.retry_at_ms === "number") st.nextTry = { anchor, atMs: d.retry_at_ms };
}

function stepBackgroundJob(st: ProjectionAcc, d: DurableEvent["data"]): void {
  if (d.background !== true) return;
  if (typeof d.call_id === "string") {
    st.backgroundCalls.set(d.call_id, String(d.state ?? "running"));
    const title = st.latestCallById.get(d.call_id)?.title;
    if (title && typeof d.job_id === "string") st.jobTitles.set(d.job_id, title);
  }
  if (typeof d.origin_run_id === "string") st.backgroundRuns.add(d.origin_run_id);
}

const callKey = (runId: string | undefined, callId: string | undefined) => `${runId ?? ""}\u0001${callId}`;

/**
 * A tool handed to the background may get its result while a later run is open: the result belongs to the call
 * that started it, not to the open run. Older job events carry no call id. Those are recognized only when the
 * starting run handed something off, the open run has not seen this call, and the event is not a start.
 */
function isLateResult(st: ProjectionAcc, d: DurableEvent["data"], callId: string): boolean {
  const startRun = st.callRuns.get(callId);
  if (!st.openRun || startRun === undefined || startRun === st.openRun) return false;
  return (
    st.backgroundCalls.has(callId) ||
    (d.state !== "running" && st.backgroundRuns.has(startRun) && !st.calls.has(callKey(st.openRun, callId)))
  );
}

/** Finds the turn an event belongs to and the message it is shown under, and files it there. */
function placeEvent(st: ProjectionAcc, e: DurableEvent, d: DurableEvent["data"], explicitRun: string | undefined) {
  const callId = typeof d.call_id === "string" ? d.call_id : undefined;
  const inlineTool = e.type === "tool.state" && callId !== undefined && callId !== "" && !callId.startsWith("prefetch");
  const inline =
    inlineTool ||
    e.type === "message.part" ||
    e.type === "context.activated" ||
    e.type === "context.bridge_handoff" ||
    e.type.startsWith("subagent.");
  // What became of a message to a subagent is known when the subagent has read it, and by then another run can be open.
  const ofItsCall = e.type === "subagent.message" || (inlineTool && isLateResult(st, d, callId));
  const late = !explicitRun && ofItsCall;
  const runId = explicitRun ?? (inline && !late ? st.openRun : undefined);
  const key = callKey(runId, callId);
  const known = callId ? (st.calls.get(key) ?? (runId ? undefined : st.latestCallById.get(callId))) : undefined;
  const input =
    (typeof d.input_id === "string" ? st.inputs.get(d.input_id) : undefined) ??
    (callId?.startsWith("prefetch-") ? st.inputs.get(callId.slice(9)) : undefined);
  const owner =
    input ??
    (runId ? st.runOwners.get(runId) : undefined) ??
    known?.owner ??
    (e.type === "tier.decision" && typeof d.message_id === "string" ? d.message_id : undefined) ??
    st.runAnchor ??
    st.owner;
  const output =
    e.type === "message.part" ||
    (inlineTool && !known && !d.parent_call_id && !d.subagent_call_id) ||
    isWindowSwitch(e);
  const inOpenRun = !!st.openRun && runId === st.openRun;
  const isText = e.type === "message.part" && d.kind !== "reasoning";
  // A text that has begun stays in one piece.
  const textAnchor = inOpenRun && isText && st.textPart?.messageId === d.message_id ? st.textPart?.anchor : undefined;
  const anchor = input ?? known?.anchor ?? textAnchor ?? (inline && inOpenRun ? st.runAnchor : undefined) ?? owner;
  if (output && inOpenRun) st.textPart = isText ? { messageId: d.message_id, anchor } : undefined;
  if (callId && runId && e.type === "tool.state") st.callRuns.set(callId, runId);
  if (callId && !st.calls.has(key)) {
    const call = { owner, anchor, title: typeof d.rationale === "string" ? d.rationale : known?.title };
    st.calls.set(key, call);
    st.latestCallById.set(callId, call);
  }
  if (anchor) {
    const shown = st.byAnchor.get(anchor);
    if (shown) shown.push(e);
    else st.byAnchor.set(anchor, [e]);
  }
  if (output && anchor && runId) st.runningAnchorByRun.set(runId, anchor);
  return { owner, anchor };
}

/**
 * Counts what has been saved of a reply. The live text has a separator between model steps, the saved parts have
 * none: the count happens here, once per event, so that no update has to read a turn again.
 */
function stepPart(st: ProjectionAcc, d: DurableEvent["data"], place: { owner: string; anchor: string }): void {
  const id = String(d.message_id ?? "");
  const offset = st.partOffsets.get(id) ?? { text: 0, reasoning: 0, anchor: place.anchor };
  offset.anchor = place.anchor;
  offset.step = d.step_id;
  const length = String(d.text ?? "").length;
  if (d.kind === "reasoning") {
    offset.reasoning += length;
  } else {
    if (offset.text && offset.textStep !== d.step_id) offset.text++;
    offset.textStep = d.step_id;
    offset.text += length;
  }
  st.partOffsets.set(id, offset);
  st.partMessageIds.add(id);
  if (place.owner) st.partTurns.add(place.owner);
  if (place.anchor && typeof d.message_id === "string" && !st.firstPartAnchor.has(d.message_id))
    st.firstPartAnchor.set(d.message_id, place.anchor);
}

const isWithdrawn = (st: ProjectionAcc, e: DurableEvent, d: DurableEvent["data"]) =>
  dismissedQuotaMessage(e) !== undefined ||
  (e.type === "input.enqueued" &&
    d.role === "system_notification" &&
    st.dismissedQuotaMessages.has(String(d.message_id ?? "")));

function stepProjection(st: ProjectionAcc, e: DurableEvent): void {
  const d = e.data ?? {};
  st.window = nextWindow(st.window, e);
  if (isWithdrawn(st, e, d)) return;
  if (e.type === "message.finalized") st.partOffsets.delete(String(d.message_id));
  const runId = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : undefined);
  stepInputDelivery(st.inputDelivery, st.inputs, e);
  stepUsage(st, e, runId);
  stepAutoHandoff(st, e, d);
  if (e.type === "input.enqueued") {
    stepInput(st, d);
    return;
  }
  if (e.type === "run.started") {
    stepRunStart(st, d, runId);
    return;
  }
  if (/^input\.(delivered|uncertain|cancelled)$/.test(e.type)) stepInputEnd(st, e, d);
  stepNotice(st, e, d, runId);
  if (e.type === "run.finished" && runId === st.openRun) st.openRun = st.runAnchor = st.textPart = undefined;
  if (e.type === "job.changed") stepBackgroundJob(st, d);
  if (!isTurnEvent(e, d)) return;
  const place = placeEvent(st, e, d, runId);
  if (e.type === "message.part") stepPart(st, d, place);
}

const sessionProjectionCache = createFoldCache<ProjectionAcc>();

function projectionView(st: ProjectionAcc): SessionTimelineProjection {
  return {
    window: st.window,
    byAnchor: st.byAnchor,
    runOwners: st.runOwners,
    firstPartAnchor: st.firstPartAnchor,
    runningAnchorByRun: st.runningAnchorByRun,
    modelByAnchor: st.modelByAnchor,
    callRuns: st.callRuns,
    backgroundCalls: st.backgroundCalls,
    jobTitles: st.jobTitles,
    runIdsByUserTurn: st.runIdsByUserTurn,
    order: st.order,
    inputDelivery: st.inputDelivery,
    dismissedQuotaMessages: st.dismissedQuotaMessages,
    turnUsages: st.turnUsages,
    quotaTerminal: st.quotaTerminal,
    quotaStarts: st.quotaStarts,
    quotaDefaultBox: st.quotaDefaultBox,
    partTurns: st.partTurns,
    partMessageIds: st.partMessageIds,
    partOffsets: st.partOffsets,
    leadingNoticesByAnchor: st.leadingNoticesByAnchor,
    tailNoticesByAnchor: st.tailNoticesByAnchor,
    nextTry: st.nextTry,
    orphanNotices: st.orphanNotices,
    pendingAutoHandoffNotice: st.pendingAutoHandoffNotice,
  };
}

/** A message that is taken back can have streamed parts under it already, which belong under the message before it. */
function dismissesShownMessage(st: ProjectionAcc, e: DurableEvent): boolean {
  const id = dismissedQuotaMessage(e);
  return id !== undefined && !st.dismissedQuotaMessages.has(id);
}

export function getSessionTimelineProjection(events: readonly DurableEvent[]): SessionTimelineProjection {
  return projectionView(
    foldEvents(sessionProjectionCache, 4, events, createProjectionAcc, stepProjection, dismissesShownMessage),
  );
}
