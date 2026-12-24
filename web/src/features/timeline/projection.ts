import { formatTokens } from "../../lib/format/tokens.ts";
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
import { isQuotaWrapFinish, isWindowSwitch } from "./turnFlow.ts";
import { INPUT_WITHDRAWN_LABEL } from "./withdrawInput.ts";

const TURN_TYPES = (t: string) =>
  t === "tool.state" ||
  t === "message.part" ||
  t === "context.activated" ||
  t === "context.bridge_handoff" ||
  t === "tier.decision" ||
  t.startsWith("prefetch.") ||
  t.startsWith("subagent.");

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

type InputDelivery = { label: string; runId?: string; cancelInputId?: string };

export interface SessionTimelineProjection {
  window: SessionWindow;
  /** Events of a turn by the input that owns its run, wherever they are shown. */
  byOwner: Map<string, DurableEvent[]>;
  /** Events by the message they are shown under: an input arriving mid-run splits the display, not the ownership. */
  byAnchor: Map<string, DurableEvent[]>;
  runOwners: Map<string, string>;
  firstPartAnchor: Map<string, string>;
  runningAnchorByRun: Map<string, string>;
  /** 工具调用所属的回合。tool.state 自己不带回合号，取它出现时正在进行的回合 / The run each tool call belongs to; tool.state carries no run id, so it is the run open when it appeared. */
  callRuns: Map<string, string>;
  /** 已转入后台的工具调用及其作业的最新状态 / Tool calls handed to the background, with their job's latest state. */
  backgroundCalls: Map<string, string>;
  runIdsByUserTurn: Map<string, string>;
  runStarts: Map<string, string>;
  /** Delivery state by input message; it says nothing about who owns the reply, the tools or the usage. */
  inputDelivery: Map<string, InputDelivery>;
  dismissedQuotaMessages: Set<string>;
  turnUsages: Map<string, TurnUsageSummary>;
  quotaTerminal: Map<string, DurableEvent>;
  quotaStarts: Map<string, DurableEvent>;
  quotaDefaultBox: { value: Map<string, string[]> | null };
  partTurns: Set<string>;
  partMessageIds: Set<string>;
  partOffsets: Map<string, { text: number; reasoning: number; textStep?: unknown; step?: unknown; anchor: string }>;
  /** 按回合锚点归属的后端告警，随各自回合展示而非堆在历史最顶部 / Backend notices grouped by turn anchor. */
  /** 非终态回合告警（展示在 turn-flow 上方，不随工具输出一直挂在底部）/ Non-terminal turn notices shown above turn-flow. */
  leadingNoticesByAnchor: Map<string, string[]>;
  /** 终态回合失败告警（run.finished 失败等，展示在 turn-flow 末尾）/ Terminal turn failure notices shown after turn-flow. */
  tailNoticesByAnchor: Map<string, string[]>;
  /** 尚未归属到任何回合的会话级告警 / Session-level notices not tied to any loaded turn. */
  orphanNotices: string[];
  /** 当前待触发的自动换窗提醒（发送消息或取消后自动消失）/ Active auto-handoff countdown notice. */
  pendingAutoHandoffNotice: string | null;
}

interface ProjectionAcc extends SessionTimelineProjection {
  inputs: Map<string, string>;
  calls: Map<string, { owner: string; anchor: string }>;
  latestCallById: Map<string, { owner: string; anchor: string }>;
  /** 有工具被转入后台的回合 / Runs that handed a tool to the background. */
  backgroundRuns: Set<string>;
  owner: string;
  openRun: string | undefined;
  continuation: string | undefined;
  textPart: { messageId: unknown; anchor: string } | undefined;
  pendingAutoHandoff: DurableEvent | undefined;
}

function createProjectionAcc(events: readonly DurableEvent[]): ProjectionAcc {
  const dismissed = events.map(dismissedQuotaMessage).filter((id) => id !== undefined);
  return {
    window: { number: 1, fromStart: false },
    byOwner: new Map(),
    byAnchor: new Map(),
    runOwners: new Map(),
    firstPartAnchor: new Map(),
    runningAnchorByRun: new Map(),
    callRuns: new Map(),
    backgroundCalls: new Map(),
    runIdsByUserTurn: new Map(),
    runStarts: new Map(),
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
    orphanNotices: [],
    pendingAutoHandoffNotice: null,
    inputs: new Map(),
    calls: new Map(),
    latestCallById: new Map(),
    backgroundRuns: new Set(),
    owner: "",
    openRun: undefined,
    continuation: undefined,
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

function stepProjection(st: ProjectionAcc, e: DurableEvent): void {
  const d = (e.data ?? {}) as Record<string, unknown>;
  // Count actual handoffs, not every epoch (revert/squash/pin). This runs in
  // the append-only timeline pass rather than rescanning long sessions on deltas.
  if (e.type === "session.created") st.window = { ...st.window, fromStart: true };
  if (isWindowSwitch(e)) {
    st.window = {
      number: st.window.number + 1,
      fromStart: st.window.fromStart,
      epoch: typeof d.epoch_id === "string" ? d.epoch_id : undefined,
    };
  }
  if (
    e.type === "context.bridge_handoff" &&
    st.window.epoch &&
    d.epoch_id === st.window.epoch &&
    (d.reason === "force" || d.reason === "requested")
  ) {
    st.window = { ...st.window, detail: handoffDetail(e) };
  }
  if (
    dismissedQuotaMessage(e) ||
    (e.type === "input.enqueued" &&
      d.role === "system_notification" &&
      st.dismissedQuotaMessages.has(String(d.message_id ?? "")))
  )
    return;
  if (e.type === "message.finalized") st.partOffsets.delete(String(d.message_id));
  const explicitRun = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : undefined);

  if (e.type === "run.started" && e.run_id && !st.runStarts.has(e.run_id)) {
    st.runStarts.set(e.run_id, e.seq);
  }

  {
    const inputId = typeof d.input_id === "string" ? d.input_id : "";
    if (e.type === "input.enqueued" && inputId && d.role === "system_notification") {
      // 通知也是一条排队的输入：前面的回合还在跑时它停在时间线末尾，要说明它在等什么。
      // 服务端在当前工具批结束后就让出回合，不等整个回合跑完；轮到它时由下面的 run.started 分支清掉。
      // A notification is a queued input too: while an earlier run is still going it sits at the
      // end of the timeline and has to say what it is waiting for. The server yields the run after
      // its current tool batch, not at its end. The run.started branch below clears the label.
      st.inputDelivery.set(String(d.message_id ?? inputId), { label: "已排队 · 当前工具结束后处理" });
    } else if (e.type === "input.enqueued" && inputId) {
      const id = String(d.message_id ?? inputId);
      if (d.requested_delivery === "steer") {
        st.inputDelivery.set(id, { label: "插话 · 打断当前输出后送达，运行中的工具转入后台" });
      } else if (d.requested_delivery === "queue") {
        st.inputDelivery.set(id, {
          label: "已排队 · 当前工具结束后送达",
          ...(d.cancelable_before_dispatch === true ? { cancelInputId: inputId } : {}),
        });
      }
    } else if (e.type === "run.started" && Array.isArray(d.input_ids)) {
      for (const input of d.input_ids) {
        const id = st.inputs.get(String(input));
        if (id) st.inputDelivery.delete(id);
      }
    } else if (e.type === "input.dispatching") {
      const id = st.inputs.get(inputId);
      if (id && st.inputDelivery.get(id)?.cancelInputId) {
        st.inputDelivery.set(id, { label: "正在投递 · 不可撤回" });
      }
    } else if (e.type === "input.delivered" || e.type === "input.uncertain" || e.type === "input.cancelled") {
      const id = st.inputs.get(inputId) ?? (typeof d.message_id === "string" ? d.message_id : undefined);
      if (id) {
        if (e.type === "input.cancelled") {
          st.inputDelivery.set(id, {
            label: d.reason === "user_cancelled_before_delivery" ? INPUT_WITHDRAWN_LABEL : "未投递",
          });
        } else if (e.type === "input.uncertain") {
          st.inputDelivery.set(id, { label: "投递未确认 · 不会自动重发", runId: e.run_id });
        } else if (d.effective_at === "next_step") {
          st.inputDelivery.set(id, { label: "已注入当前回合", runId: e.run_id });
        } else {
          st.inputDelivery.delete(id);
        }
      }
    }
  }

  if (e.type === "run.finished") {
    const runId = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : "");
    if (runId) {
      const usage = parseTurnUsage(e.data);
      if (usage) {
        st.turnUsages.set(runId, usage);
      }
    }
  }
  if (e.run_id && (e.type === "run.finished" || e.type === "run.quota.started")) {
    if (e.type === "run.finished") st.quotaTerminal.set(e.run_id, e);
    else st.quotaStarts.set(e.run_id, e);
    st.quotaDefaultBox.value = null;
  }

  if (e.type === "input.enqueued") {
    st.owner = String(d.message_id ?? d.input_id ?? "");
    if (typeof d.input_id === "string") st.inputs.set(d.input_id, st.owner);
    if (st.openRun && st.owner) st.continuation = st.owner;
    if (st.pendingAutoHandoff) {
      st.pendingAutoHandoff = undefined;
      st.pendingAutoHandoffNotice = null;
    }
    return;
  }
  if (e.type === "run.started") {
    const ids = Array.isArray(d.input_ids) ? d.input_ids.map(String) : [];
    const runOwner = ids.map((i) => st.inputs.get(i)).find(Boolean) ?? st.owner;
    st.openRun = explicitRun;
    st.continuation = st.textPart = undefined;
    if (st.openRun && runOwner) {
      st.runOwners.set(st.openRun, runOwner);
      st.runIdsByUserTurn.set(runOwner, st.openRun);
    }
    if (st.pendingAutoHandoff) {
      st.pendingAutoHandoff = undefined;
      st.pendingAutoHandoffNotice = null;
    }
    return;
  }
  if (e.type === "context.bridge_auto_handoff_planned") {
    st.pendingAutoHandoff = e;
    st.pendingAutoHandoffNotice = String(d.message ?? "将自动换窗；5 秒内发送消息可取消。");
  } else if (
    st.pendingAutoHandoff &&
    e.type === "context.bridge_auto_handoff_cancelled" &&
    e.run_id === st.pendingAutoHandoff.run_id
  ) {
    st.pendingAutoHandoff = undefined;
    st.pendingAutoHandoffNotice = null;
  }
  const notice = eventNoticeMessage(e);
  if (notice !== null) {
    const noticeAnchor = (explicitRun ? st.runOwners.get(explicitRun) : undefined) ?? st.continuation ?? st.owner;
    if (noticeAnchor) {
      const afterReply =
        e.type === "run.finished" ||
        e.type === "context.bridge_auto_handoff_skipped" ||
        d.code === "TURN_PERSIST_SKIPPED";
      const bucket = afterReply ? st.tailNoticesByAnchor : st.leadingNoticesByAnchor;
      const bucketList = bucket.get(noticeAnchor);
      if (!bucketList) bucket.set(noticeAnchor, [notice]);
      else if (!bucketList.includes(notice)) bucketList.push(notice);
    } else if (!st.orphanNotices.includes(notice)) {
      // A new array: the page reads this one through a memo, which compares by identity.
      st.orphanNotices = [...st.orphanNotices, notice].slice(-NOTICE_LIMIT);
    }
  }
  if (e.type === "run.finished" && explicitRun === st.openRun) {
    st.openRun = st.continuation = st.textPart = undefined;
  }
  if (e.type === "job.changed" && d.background === true) {
    if (typeof d.call_id === "string") {
      st.backgroundCalls.set(d.call_id, String(d.state ?? "running"));
    }
    if (typeof d.origin_run_id === "string") st.backgroundRuns.add(d.origin_run_id);
  }
  if (
    !TURN_TYPES(e.type) &&
    !isQuotaWrapFinish(e) &&
    !(
      e.type === "run.finished" &&
      d.status === "failed" &&
      (blockerSummary(d.reason) || safetyBlockReason(d.reason))
    ) &&
    !(e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(d.code ?? "")))
  )
    return;

  const byInput = typeof d.input_id === "string" ? st.inputs.get(d.input_id) : undefined;
  const callId = typeof d.call_id === "string" ? d.call_id : undefined;
  const byCallInput = callId?.startsWith("prefetch-") ? st.inputs.get(callId.slice(9)) : undefined;
  const inlineTool = e.type === "tool.state" && callId && !callId.startsWith("prefetch");
  const inline =
    e.type === "message.part" ||
    inlineTool ||
    e.type === "context.activated" ||
    e.type === "context.bridge_handoff" ||
    e.type.startsWith("subagent.");
  // 转入后台的工具可能在后面的回合进行中才拿到结果：结果仍属于发起它的那次调用，不算当前回合的新工具。
  // 旧记录的作业事件不带 call_id，只按“发起回合转过后台、当前回合没见过这个调用、且不是开始事件”来认。
  // A tool handed to the background may get its result while a later run is open: the result belongs to the call
  // that started it, not to the open run. Older job events carry no call_id, so those are recognized only when the
  // starting run handed something off, the open run has not seen this call, and the event is not a start.
  const startRun = callId ? st.callRuns.get(callId) : undefined;
  const handedOff =
    !!inlineTool &&
    callId !== undefined &&
    !explicitRun &&
    !!st.openRun &&
    startRun !== undefined &&
    startRun !== st.openRun &&
    (st.backgroundCalls.has(callId) ||
      (d.state !== "running" && st.backgroundRuns.has(startRun) && !st.calls.has(st.openRun + "\u0001" + callId)));
  const runId = explicitRun ?? (inline && !handedOff ? st.openRun : undefined);
  const byRun = runId ? st.runOwners.get(runId) : undefined;
  const callKey = (runId ?? "") + "\u0001" + callId;
  const known = callId ? (st.calls.get(callKey) ?? (runId ? undefined : st.latestCallById.get(callId))) : undefined;
  const input = byInput ?? byCallInput;
  const who =
    input ??
    byRun ??
    known?.owner ??
    (e.type === "tier.decision" && typeof d.message_id === "string" ? d.message_id : undefined) ??
    st.owner;
  const output =
    e.type === "message.part" ||
    (inlineTool && !known && !d.parent_call_id && !d.subagent_call_id) ||
    isWindowSwitch(e);
  const inOpenRun = !!st.openRun && runId === st.openRun;
  const isText = e.type === "message.part" && d.kind !== "reasoning";
  const textAnchor =
    inOpenRun && isText && st.textPart && st.textPart.messageId === d.message_id ? st.textPart.anchor : undefined;
  const anchor = input ?? known?.anchor ?? textAnchor ?? (inline && inOpenRun ? st.continuation : undefined) ?? who;
  if (output && inOpenRun) st.textPart = isText ? { messageId: d.message_id, anchor } : undefined;
  if (callId && runId && e.type === "tool.state") st.callRuns.set(callId, runId);
  if (callId && !st.calls.has(callKey)) {
    const rec = { owner: who, anchor };
    st.calls.set(callKey, rec);
    st.latestCallById.set(callId, rec);
  }
  if (who) {
    const prev = st.byOwner.get(who);
    if (prev) prev.push(e);
    else st.byOwner.set(who, [e]);
  }
  if (anchor) {
    const prev = st.byAnchor.get(anchor);
    if (prev) prev.push(e);
    else st.byAnchor.set(anchor, [e]);
  }
  if (e.type === "message.part") {
    const mid = String(d.message_id ?? "");
    // Live text contains a separator between model steps; durable parts do not.
    // Track offsets in the existing append pass, not by rescanning a turn per delta.
    const offset = st.partOffsets.get(mid) ?? { text: 0, reasoning: 0, anchor };
    offset.anchor = anchor;
    offset.step = d.step_id;
    const length = String(d.text ?? "").length;
    if (isText) {
      if (offset.text && offset.textStep !== d.step_id) offset.text++;
      offset.textStep = d.step_id;
      offset.text += length;
    } else {
      offset.reasoning += length;
    }
    st.partOffsets.set(mid, offset);
    if (!st.partMessageIds.has(mid)) {
      st.partMessageIds.add(mid);
    }
    if (who && !st.partTurns.has(who)) {
      st.partTurns.add(who);
    }
    if (anchor && typeof d.message_id === "string" && !st.firstPartAnchor.has(d.message_id)) {
      st.firstPartAnchor.set(d.message_id, anchor);
    }
  }
  if (output && anchor && runId) {
    st.runningAnchorByRun.set(runId, anchor);
  }
}

const sessionProjectionCache = createFoldCache<ProjectionAcc>();

function projectionView(st: ProjectionAcc): SessionTimelineProjection {
  return {
    window: st.window,
    byOwner: st.byOwner,
    byAnchor: st.byAnchor,
    runOwners: st.runOwners,
    firstPartAnchor: st.firstPartAnchor,
    runningAnchorByRun: st.runningAnchorByRun,
    callRuns: st.callRuns,
    backgroundCalls: st.backgroundCalls,
    runIdsByUserTurn: st.runIdsByUserTurn,
    runStarts: st.runStarts,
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

/** The text of a window card: a bridge handoff carries the reason and the usage before the switch. */
export function handoffDetail(bridge: DurableEvent | undefined): string {
  if (!bridge) return "";
  const why = bridge.data.reason === "force" ? "超过上限，自动换窗" : "模型记账后主动换窗";
  const tokens = Number(bridge.data.input_tokens);
  return Number.isFinite(tokens) && tokens > 0 ? `${why} · 换窗前约 ${formatTokens(tokens)} tokens` : why;
}
