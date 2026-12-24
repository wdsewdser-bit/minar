import { INPUT_WITHDRAWN_LABEL } from "./inputCancelCore.ts";
import {
  blockerSummary,
  canApplyContextUsage,
  compareDecimal,
  createWeakAppendCache,
  eventNoticeMessage,
  NOTICE_LIMIT,
  runWeakAppendCache,
  SAFETY_RETRY_CODES,
  safetyBlockReason,
} from "./stateCore.ts";
import type { ContextUsage, DurableEvent, LiveBlock, TurnQuotaReadings, TurnUsageSummary } from "./types.ts";

/** 预取公共原因码的中文说明；未知码兜底“已跳过”，不向用户显示原始码 / Chinese labels for prefetch reason codes. */
export const PREFETCH_REASON_LABELS: Record<string, string> = {
  main_not_dearer: "主模型不比子代理贵，预取不省钱",
  non_positive_net: "预计省不下钱",
  positive_net: "预计能省钱",
  unknown_price: "缺少价格数据",
  locating: "正在本地定位",
  investigating: "正在只读调查",
  precise_local: "本地精确定位完成",
  ranked_local: "排名定位完成",
  subagent_disabled: "未启用预取子代理",
  no_evidence: "未注入预取证据",
  agent_finished: "只读调查完成",
  timeout: "预取超时，继续主对话",
  fallback: "已回退到主对话",
  net_negative_auto_off: "净收益为负，已自动关闭决策 API",
  explicit_skip: "本回合已跳过预取",
  disabled: "预取未启用",
  no_source_workset: "没有可定位的源码文件",
  classifier_failed: "预取判断失败",
  slice_generation_failed: "定位坐标生成失败",
  source_read_failed: "源码读取失败",
  slice_rejected: "定位结果未通过校验",
  vision_failed: "图片信息提取失败",
  vision_unsupported: "当前预取模型不支持图片",
  not_needed: "不需要预取",
  evidence_ready: "预取证据已就绪",
};

/**
 * 只用服务端给的中文说明或已知码；原始 reason 文本和未知码一律显示“已跳过” /
 * Prefer the server label, then a known code; raw reasons and unknown codes fall back to “已跳过”.
 */
export function prefetchReasonLabel(data: Record<string, unknown> | undefined): string | null {
  if (!data) return null;
  if (typeof data.reason_label === "string" && data.reason_label.trim() && /[一-鿿]/.test(data.reason_label))
    return data.reason_label;
  const code =
    typeof data.reason_code === "string" ? data.reason_code : typeof data.reason === "string" ? data.reason : "";
  if (!code) return null;
  return PREFETCH_REASON_LABELS[code] ?? "已跳过";
}

const TURN_TYPES = (t: string) =>
  t === "tool.state" ||
  t === "message.part" ||
  t === "context.activated" ||
  t === "context.bridge_handoff" ||
  t === "tier.decision" ||
  t.startsWith("prefetch.") ||
  t.startsWith("subagent.");

/** Group events by the input that owns the run, independent of display position. */
function ensureSortedBySeq(events: readonly DurableEvent[]): readonly DurableEvent[] {
  for (let i = 1; i < events.length; i++) {
    if (compareDecimal(events[i - 1].seq ?? "0", events[i].seq ?? "0") > 0) {
      return [...events].sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
    }
  }
  return events;
}

type InputDelivery = { label: string; runId?: string; cancelInputId?: string };

export interface SessionWindow {
  number: number;
  fromStart: boolean;
  epoch?: string;
  detail?: string;
}

export function windowLabel(window: SessionWindow): string {
  const n = (window.fromStart ? "" : "至少") + "第 " + window.number + " 窗";
  return window.number === 1 ? n : n + " · 上次换窗：" + (window.detail || "上下文交接（未记录触发原因）");
}

export interface SessionTimelineProjection {
  window: SessionWindow;
  byOwner: Map<string, DurableEvent[]>;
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
  noticesByAnchor: Map<string, string[]>;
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
  lastSeq: string;
  outOfOrder: boolean;
  inputs: Map<string, string>;
  calls: Map<string, { owner: string; anchor: string }>;
  latestCallById: Map<string, { owner: string; anchor: string }>;
  /** 有工具被转入后台的回合 / Runs that handed a tool to the background. */
  backgroundRuns: Set<string>;
  owner: string;
  openRun: string | undefined;
  continuation: string | undefined;
  textPart: { messageId: unknown; anchor: string } | undefined;
  runIdsInputs: Map<string, string>;
  runIdsOwner: string;
  deliveryByInput: Map<string, string>;
  pendingAutoHandoff: DurableEvent | undefined;
}

function createProjectionAcc(): ProjectionAcc {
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
    dismissedQuotaMessages: new Set(),
    turnUsages: new Map(),
    quotaTerminal: new Map(),
    quotaStarts: new Map(),
    quotaDefaultBox: { value: new Map() },
    partTurns: new Set(),
    partMessageIds: new Set(),
    partOffsets: new Map(),
    noticesByAnchor: new Map(),
    leadingNoticesByAnchor: new Map(),
    tailNoticesByAnchor: new Map(),
    orphanNotices: [],
    pendingAutoHandoffNotice: null,
    lastSeq: "0",
    outOfOrder: false,
    inputs: new Map(),
    calls: new Map(),
    latestCallById: new Map(),
    backgroundRuns: new Set(),
    owner: "",
    openRun: undefined,
    continuation: undefined,
    textPart: undefined,
    runIdsInputs: new Map(),
    runIdsOwner: "",
    deliveryByInput: new Map(),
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
    st.window = { ...st.window, detail: windowDetailFromHandoff(e) };
  }
  const dismissed = dismissedQuotaMessage(e);
  if (dismissed && !st.dismissedQuotaMessages.has(dismissed)) {
    // A queued row may already anchor streaming pieces. Replay once without that
    // input so hiding the obsolete card never hides the running reply or tools.
    st.outOfOrder = true;
    return;
  }
  if (
    dismissed ||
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

  if (e.type === "input.enqueued") {
    st.runIdsOwner = String(d.message_id ?? d.input_id ?? "");
    if (typeof d.input_id === "string") st.runIdsInputs.set(d.input_id, st.runIdsOwner);
  } else if (e.type === "run.started") {
    const ids = Array.isArray(d.input_ids) ? (d.input_ids as unknown[]).map(String) : [];
    const runOwner = ids.map((i) => st.runIdsInputs.get(i)).find(Boolean) ?? st.runIdsOwner;
    const runId = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : "");
    if (runOwner && runId) {
      st.runIdsByUserTurn.set(runOwner, runId);
    }
  }

  {
    const inputId = typeof d.input_id === "string" ? d.input_id : "";
    if (e.type === "input.enqueued" && inputId && d.role === "system_notification") {
      // 通知也是一条排队的输入：前面的回合还在跑时它停在时间线末尾，要说明它在等什么。
      // 服务端在当前工具批结束后就让出回合，不等整个回合跑完；轮到它时由下面的 run.started 分支清掉。
      // A notification is a queued input too: while an earlier run is still going it sits at the
      // end of the timeline and has to say what it is waiting for. The server yields the run after
      // its current tool batch, not at its end. The run.started branch below clears the label.
      const id = String(d.message_id ?? inputId);
      st.deliveryByInput.set(inputId, id);
      st.inputDelivery.set(id, { label: "已排队 · 当前工具结束后处理" });
    } else if (e.type === "input.enqueued" && inputId) {
      const id = String(d.message_id ?? inputId);
      st.deliveryByInput.set(inputId, id);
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
        const id = st.deliveryByInput.get(String(input));
        if (id && st.inputDelivery.has(id)) {
          st.inputDelivery.delete(id);
        }
      }
    } else if (e.type === "input.dispatching") {
      const id = st.deliveryByInput.get(inputId);
      if (id && st.inputDelivery.get(id)?.cancelInputId) {
        st.inputDelivery.set(id, { label: "正在投递 · 不可撤回" });
      }
    } else if (e.type === "input.delivered" || e.type === "input.uncertain" || e.type === "input.cancelled") {
      const id = st.deliveryByInput.get(inputId) ?? (typeof d.message_id === "string" ? d.message_id : undefined);
      if (id) {
        if (e.type === "input.cancelled") {
          st.inputDelivery.set(id, {
            label: d.reason === "user_cancelled_before_delivery" ? INPUT_WITHDRAWN_LABEL : "未投递",
          });
        } else if (e.type === "input.uncertain") {
          st.inputDelivery.set(id, { label: "投递未确认 · 不会自动重发", runId: e.run_id });
        } else if (d.effective_at === "next_step") {
          st.inputDelivery.set(id, { label: "已注入当前回合", runId: e.run_id });
        } else if (st.inputDelivery.has(id)) {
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
      const list = st.noticesByAnchor.get(noticeAnchor);
      if (!list) st.noticesByAnchor.set(noticeAnchor, [notice]);
      else if (!list.includes(notice)) list.push(notice);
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

const sessionProjectionCache = createWeakAppendCache<ProjectionAcc>();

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
    noticesByAnchor: st.noticesByAnchor,
    leadingNoticesByAnchor: st.leadingNoticesByAnchor,
    tailNoticesByAnchor: st.tailNoticesByAnchor,
    orphanNotices: st.orphanNotices,
    pendingAutoHandoffNotice: st.pendingAutoHandoffNotice,
  };
}

export function getSessionTimelineProjection(events: readonly DurableEvent[]): SessionTimelineProjection {
  if (events.length === 0) return createProjectionAcc();
  let st = runWeakAppendCache(sessionProjectionCache, events, 4, createProjectionAcc, (acc, e) => {
    if (acc.outOfOrder) return;
    const seq = e.seq ?? "0";
    if (compareDecimal(seq, acc.lastSeq) < 0) {
      acc.outOfOrder = true;
      return;
    }
    acc.lastSeq = seq;
    stepProjection(acc, e);
  });
  if (st.outOfOrder) {
    const sorted = ensureSortedBySeq(events);
    const rebuilt = createProjectionAcc();
    for (const e of sorted) {
      const id = dismissedQuotaMessage(e);
      if (id) rebuilt.dismissedQuotaMessages.add(id);
    }
    for (const e of sorted) {
      rebuilt.lastSeq = e.seq ?? "0";
      stepProjection(rebuilt, e);
    }
    sessionProjectionCache.byArray.set(events, {
      events,
      len: events.length,
      first: events[0],
      last: events[events.length - 1],
      state: rebuilt,
    });
    st = rebuilt;
  }
  return projectionView(st);
}

/** Group events by the input that owns the run, independent of display position. */
export function eventsByTurn(events: DurableEvent[]): Map<string, DurableEvent[]> {
  return layoutTurnEvents(events).byOwner;
}

/**
 * 工具所在的回合是否已经结束。回合被打断（比如服务重启）时工具收不到结束事件，
 * 之后会话又开始新回合，旧工具不能继续按“进行中”显示。按回合判断而不按界面上的
 * 回合块判断：回合中途插入的消息会把同一回合拆成两块，前一块里的工具可能还在跑。
 * Whether the run a tool call belongs to is over. An interrupted run (a server restart, say)
 * never delivers the tool's final event, and once the session starts another run the old tool
 * must stop showing as in progress. Decided by run, not by the turn block on screen: a message
 * arriving mid-run splits one run into two blocks, and a tool in the first may still be running.
 */
export function callRunEnded(
  callRuns: ReadonlyMap<string, string>,
  callId: string,
  activeRunId?: string | null,
): boolean {
  if (!activeRunId) return true;
  const run = callRuns.get(callId);
  return run !== undefined && run !== activeRunId;
}

/**
 * 工具调用是否已转入后台、作业还在跑。插话会让运行中的工具转入后台：它所在的回合结束了，
 * 但工具没有被中断，结果稍后送达。
 * Whether a tool call was handed to the background and its job is still running. A steer hands
 * the running tool off: its run is over, but the tool was not interrupted and reports back later.
 */
export function callInBackground(backgroundCalls: ReadonlyMap<string, string>, callId: string): boolean {
  const state = backgroundCalls.get(callId);
  return state === "running" || state === "queued";
}

/** An input arriving mid-run breaks the display flow, not the run's ownership. */
export function layoutTurnEvents(events: DurableEvent[], activeRunId?: string | null) {
  const proj = getSessionTimelineProjection(events);
  return {
    byOwner: proj.byOwner,
    byAnchor: proj.byAnchor,
    runOwners: proj.runOwners,
    firstPartAnchor: proj.firstPartAnchor,
    runningAnchor: activeRunId ? proj.runningAnchorByRun.get(activeRunId) : undefined,
  };
}
export type GroupChildSegment =
  { kind: "reasoning"; key: string; text: string; messageId: string } | { kind: "tool"; key: string; callId: string };

export type FlowSegment =
  | GroupChildSegment
  | { kind: "text"; key: string; text: string; messageId: string }
  | { kind: "report"; key: string; callId: string; text: string; images?: unknown[] }
  | { kind: "group"; key: string; callId: string; items: GroupChildSegment[] }
  | { kind: "window"; key: string; detail: string };

/** A controlled quota wrap ends the model turn, not its background work. */
export const isQuotaWrapFinish = (e: DurableEvent) =>
  e.type === "run.finished" && e.data.reason === "quota_paused" && e.data.status === "cancelled";

export const isWindowSwitch = (e: DurableEvent) =>
  e.type === "context.activated" && e.data?.reason === "skeletal_handoff";

/** 换窗卡片的说明；桥接换窗带有原因和换窗前用量 / Card detail; bridge switches carry reason and prior usage. */
export function windowSwitchDetail(activation: DurableEvent, events: DurableEvent[]): string {
  const bridge = events.find(
    (e) => e.type === "context.bridge_handoff" && e.data?.epoch_id === activation.data?.epoch_id,
  );
  if (!bridge) return "";
  const why = bridge.data.reason === "force" ? "超过上限，自动换窗" : "模型记账后主动换窗";
  const tokens = Number(bridge.data.input_tokens);
  return Number.isFinite(tokens) && tokens > 0 ? `${why} · 换窗前约 ${Math.round(tokens / 1000)}k tokens` : why;
}

/** 正文里的 <note> 是账本记录，不展示；代码里的原样保留 / Inline notes are ledger records; keep ones quoted in code. */
export const stripNotes = (text: string) =>
  !text.includes("<note")
    ? text.trimEnd()
    : text
        .replace(
          /(\x60{3}[\s\S]*?(?:\x60{3}|$)|\x60[^\x60\n]*\x60)|<note\b[^<>]*\/>|<note\b[^<>]*>[\s\S]*?<\/note>|<note\s+kind=(?![\s\S]*<\/note>)[\s\S]*$/g,
          (_m, code?: string) => code ?? "",
        )
        .trimEnd();

/**
 * 按 seq 把思考、正文分块和工具调用排成一条时间线：相邻同类分块合并；
 * 同一 call_id 只占首次出现的位置 / Interleave parts and tool calls by seq; one slot per call_id.
 */
function extractReportText(d: Record<string, unknown>): string {
  if (typeof d.text === "string" && d.text.trim()) return d.text.trim();
  for (const field of [d.arguments, d.input]) {
    if (field && typeof field === "object" && !Array.isArray(field)) {
      const t = (field as Record<string, unknown>).text;
      if (typeof t === "string" && t.trim()) return t.trim();
    }
  }
  return "";
}

type LiveTail = { messageId: string; text: string; reasoning: string };

// Once a turn has durable parts the aggregate live card is hidden. Keep its
// not-yet-committed suffix visible without inserting provisional cursor rows.
export function pendingTurnTails(projection: SessionTimelineProjection, blocks: LiveBlock[]) {
  const tails = new Map<string, LiveTail>();
  for (const block of blocks) {
    const offset = projection.partOffsets.get(block.message_id);
    if (!offset?.anchor) continue;
    const separator = offset.text && offset.textStep !== offset.step && block.text[offset.text] === "\n" ? 1 : 0;
    const text = block.text.slice(offset.text + separator);
    const reasoning = block.reasoning?.slice(offset.reasoning) ?? "";
    if (text || reasoning) tails.set(offset.anchor, { messageId: block.message_id, text, reasoning });
  }
  return tails;
}

export interface TurnFlowOptions {
  pending?: LiveTail;
  isPinnedOutside?: (seg: GroupChildSegment) => boolean;
  /** 运行中：最后一段思考留在分组外，实时可见 / While running keep the trailing reasoning outside groups. */
  liveTail?: boolean;
}

export function resolveGroupFoldKey(callIds: readonly string[], liveGroupKeys: Map<string, string>): string {
  let key: string | undefined;
  for (const id of callIds) {
    const existing = liveGroupKeys.get(id);
    if (existing) {
      key = existing;
      break;
    }
  }
  if (!key && callIds.length > 0) {
    key = "group:" + callIds[0];
  }
  if (key) {
    for (const id of callIds) {
      liveGroupKeys.set(id, key);
    }
  }
  return key ?? "group:";
}

interface TurnFlowAcc {
  lastSeq: string;
  outOfOrder: boolean;
  seen: Set<string>;
  reports: Map<string, number>; // callId -> index in rawOut
  handoffsByEpoch: Map<string, DurableEvent>;
  rawOut: FlowSegment[];
  // Cleaned segments mapped 1:1 from rawOut (null if empty stripped text)
  cleanedByRaw: (FlowSegment | null)[];
  cleanedOut: FlowSegment[];
  dirtyCleaned: boolean;
  // Stabilized grouped cache by mode key
  groupedCache: Map<string, FlowSegment[]>;
  // Incremental stripNotes cache for streaming tail text
  pendingStrip?: { raw: string; stripped: string };
}

function createTurnFlowAcc(): TurnFlowAcc {
  return {
    lastSeq: "0",
    outOfOrder: false,
    seen: new Set(),
    reports: new Map(),
    handoffsByEpoch: new Map(),
    rawOut: [],
    cleanedByRaw: [],
    cleanedOut: [],
    dirtyCleaned: false,
    groupedCache: new Map(),
  };
}

function windowDetailFromHandoff(bridge: DurableEvent | undefined): string {
  if (!bridge) return "";
  const why = bridge.data.reason === "force" ? "超过上限，自动换窗" : "模型记账后主动换窗";
  const tokens = Number(bridge.data.input_tokens);
  return Number.isFinite(tokens) && tokens > 0 ? `${why} · 换窗前约 ${Math.round(tokens / 1000)}k tokens` : why;
}

function stepTurnFlowAcc(st: TurnFlowAcc, e: DurableEvent): void {
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "context.bridge_handoff" && typeof d.epoch_id === "string") {
    st.handoffsByEpoch.set(d.epoch_id, e);
    // Update any earlier window switch card referencing this epoch
    for (let i = 0; i < st.rawOut.length; i++) {
      const seg = st.rawOut[i];
      if (seg.kind === "window") {
        // Recompute detail if it was empty
        if (!seg.detail) {
          const detail = windowDetailFromHandoff(e);
          if (detail) {
            const updated: FlowSegment = { ...seg, detail };
            st.rawOut[i] = updated;
            st.cleanedByRaw[i] = updated;
            st.dirtyCleaned = true;
          }
        }
      }
    }
    return;
  }
  if (isWindowSwitch(e)) {
    const epochId = typeof d.epoch_id === "string" ? d.epoch_id : undefined;
    const detail = epochId ? windowDetailFromHandoff(st.handoffsByEpoch.get(epochId)) : "";
    const seg: FlowSegment = { kind: "window", key: e.seq, detail };
    st.rawOut.push(seg);
    st.cleanedByRaw.push(seg);
    st.dirtyCleaned = true;
    return;
  }
  if (e.type === "message.part") {
    const kind = d.kind === "reasoning" ? "reasoning" : "text";
    const text = String(d.text ?? "");
    const lastIdx = st.rawOut.length - 1;
    const last = lastIdx >= 0 ? st.rawOut[lastIdx] : undefined;
    const messageId = String(d.message_id ?? "");
    if (
      last &&
      (last.kind === "reasoning" || last.kind === "text") &&
      last.kind === kind &&
      last.messageId === messageId
    ) {
      const nextText = last.text + text;
      if (last.kind === "text") {
        const updated: Extract<FlowSegment, { kind: "text" }> = {
          kind: "text",
          key: last.key,
          text: nextText,
          messageId,
        };
        st.rawOut[lastIdx] = updated;
        const stripped = stripNotes(nextText);
        st.cleanedByRaw[lastIdx] = stripped ? { kind: "text", key: last.key, text: stripped, messageId } : null;
      } else {
        const updated: Extract<FlowSegment, { kind: "reasoning" }> = {
          kind: "reasoning",
          key: last.key,
          text: nextText,
          messageId,
        };
        st.rawOut[lastIdx] = updated;
        st.cleanedByRaw[lastIdx] = updated;
      }
    } else {
      if (kind === "text") {
        const seg: Extract<FlowSegment, { kind: "text" }> = { kind: "text", key: e.seq, text, messageId };
        st.rawOut.push(seg);
        const stripped = stripNotes(text);
        st.cleanedByRaw.push(stripped ? { kind: "text", key: e.seq, text: stripped, messageId } : null);
      } else {
        const seg: Extract<FlowSegment, { kind: "reasoning" }> = { kind: "reasoning", key: e.seq, text, messageId };
        st.rawOut.push(seg);
        st.cleanedByRaw.push(seg);
      }
    }
    st.dirtyCleaned = true;
    return;
  }
  if (e.type === "tool.state" && typeof d.call_id === "string" && !String(d.call_id).startsWith("prefetch")) {
    if (
      (typeof d.parent_call_id === "string" && d.parent_call_id) ||
      (typeof d.subagent_call_id === "string" && d.subagent_call_id)
    ) {
      return;
    }
    if (d.name === "report") {
      const reportText = extractReportText(d);
      const existingIdx = st.reports.get(d.call_id);
      if (existingIdx !== undefined) {
        const existing = st.rawOut[existingIdx] as Extract<FlowSegment, { kind: "report" }>;
        const updated: Extract<FlowSegment, { kind: "report" }> = {
          ...existing,
          ...(reportText ? { text: reportText } : {}),
          ...(Array.isArray(d.images) ? { images: d.images } : {}),
        };
        st.rawOut[existingIdx] = updated;
        st.cleanedByRaw[existingIdx] = updated;
        st.dirtyCleaned = true;
        return;
      }
      st.seen.add(d.call_id);
      const seg: Extract<FlowSegment, { kind: "report" }> = {
        kind: "report",
        key: e.seq,
        callId: d.call_id,
        text: reportText,
        ...(Array.isArray(d.images) ? { images: d.images } : {}),
      };
      st.reports.set(d.call_id, st.rawOut.length);
      st.rawOut.push(seg);
      st.cleanedByRaw.push(seg);
      st.dirtyCleaned = true;
      return;
    }
    if (st.seen.has(d.call_id)) return;
    st.seen.add(d.call_id);
    const seg: FlowSegment = { kind: "tool", key: e.seq, callId: d.call_id };
    st.rawOut.push(seg);
    st.cleanedByRaw.push(seg);
    st.dirtyCleaned = true;
  }
}

function sameSegment(a: FlowSegment, b: FlowSegment): boolean {
  if (a === b) return true;
  if (a.kind !== b.kind || a.key !== b.key) return false;
  if (a.kind === "text" && b.kind === "text") return a.text === b.text && a.messageId === b.messageId;
  if (a.kind === "reasoning" && b.kind === "reasoning") return a.text === b.text && a.messageId === b.messageId;
  if (a.kind === "tool" && b.kind === "tool") return a.callId === b.callId;
  if (a.kind === "report" && b.kind === "report")
    return a.callId === b.callId && a.text === b.text && a.images === b.images;
  if (a.kind === "window" && b.kind === "window") return a.detail === b.detail;
  if (a.kind === "group" && b.kind === "group") {
    return (
      a.callId === b.callId &&
      a.items.length === b.items.length &&
      a.items.every((item, i) => sameSegment(item, b.items[i]))
    );
  }
  return false;
}

const turnFlowCache = createWeakAppendCache<TurnFlowAcc>();

function groupSegments(
  visible: readonly FlowSegment[],
  liveTail: boolean,
  isPinned?: (seg: GroupChildSegment) => boolean,
): FlowSegment[] {
  const grouped: FlowSegment[] = [];
  let run: GroupChildSegment[] = [];
  const flushRun = () => {
    if (run.length === 0) return;
    const tools = run.filter((s): s is Extract<GroupChildSegment, { kind: "tool" }> => s.kind === "tool");
    if (tools.length >= 2) {
      grouped.push({ kind: "group", key: tools[0].callId, callId: tools[0].callId, items: run });
    } else {
      grouped.push(...run);
    }
    run = [];
  };
  for (const seg of visible) {
    if ((seg.kind === "tool" || seg.kind === "reasoning") && !isPinned?.(seg)) {
      run.push(seg);
    } else {
      flushRun();
      grouped.push(seg);
    }
  }
  const tail = liveTail && run.at(-1)?.kind === "reasoning" ? run.pop() : undefined;
  flushRun();
  if (tail) grouped.push(tail);
  return grouped;
}

function stripNotesCached(st: TurnFlowAcc, raw: string): string {
  if (!raw.includes("<note")) return raw.trimEnd();
  const prev = st.pendingStrip;
  if (prev && prev.raw === raw) return prev.stripped;
  if (prev && raw.startsWith(prev.raw)) {
    const delta = raw.slice(prev.raw.length);
    const tailWindow = prev.raw.slice(-16);
    if (
      !delta.includes("<note") &&
      !delta.includes("</note") &&
      !delta.includes("`") &&
      !tailWindow.includes("<") &&
      !prev.raw.includes("<note kind=")
    ) {
      const stripped = (prev.stripped + delta).trimEnd();
      st.pendingStrip = { raw, stripped };
      return stripped;
    }
  }
  const stripped = stripNotes(raw);
  st.pendingStrip = { raw, stripped };
  return stripped;
}

export function turnFlow(events: DurableEvent[], options?: TurnFlowOptions): FlowSegment[] {
  if (events.length === 0) return [];
  let st = runWeakAppendCache(turnFlowCache, events, 16, createTurnFlowAcc, (acc, e) => {
    if (acc.outOfOrder) return;
    const seq = e.seq ?? "0";
    if (compareDecimal(seq, acc.lastSeq) < 0) {
      acc.outOfOrder = true;
      return;
    }
    acc.lastSeq = seq;
    stepTurnFlowAcc(acc, e);
  });
  if (st.outOfOrder) {
    const sorted = ensureSortedBySeq(events);
    st = createTurnFlowAcc();
    for (const e of sorted) {
      st.lastSeq = e.seq ?? "0";
      stepTurnFlowAcc(st, e);
    }
    turnFlowCache.byArray.set(events, {
      events,
      len: events.length,
      first: events[0],
      last: events[events.length - 1],
      state: st,
    });
  }
  if (st.dirtyCleaned) {
    const cleaned: FlowSegment[] = [];
    for (const seg of st.cleanedByRaw) {
      if (seg) cleaned.push(seg);
    }
    st.cleanedOut = cleaned;
    st.dirtyCleaned = false;
    st.groupedCache.clear();
  }
  const pending = options?.pending;
  const liveTail = !!options?.liveTail;
  const isPinned = options?.isPinnedOutside;
  const baseKey = liveTail ? "live" : "settled";
  if (!isPinned && !pending) {
    const cached = st.groupedCache.get(baseKey);
    if (cached) return cached;
  }

  let grouped: FlowSegment[];
  // Keep completed segments cached during streaming when pending only appends/updates a text tail.
  const canFastAppendText =
    !!pending &&
    !isPinned &&
    !pending.reasoning &&
    !!pending.text &&
    (() => {
      const last = st.rawOut.at(-1);
      return !last || last.kind === "text" || last.kind === "report" || last.kind === "window";
    })();
  if (canFastAppendText && pending) {
    let base = st.groupedCache.get(baseKey);
    if (!base) {
      base = groupSegments(st.cleanedOut, liveTail);
      st.groupedCache.set(baseKey, base);
    }
    const last = st.rawOut.at(-1);
    const merge = last?.kind === "text" && last.messageId === pending.messageId;
    const raw = merge ? last.text + pending.text : pending.text;
    const text = stripNotesCached(st, raw);
    const dropLast = merge && !!st.cleanedByRaw.at(-1);
    grouped = dropLast ? base.slice(0, -1) : base.slice();
    if (text) grouped.push({ kind: "text", key: merge ? last.key : "live:text", messageId: pending.messageId, text });
  } else {
    let visible = st.cleanedOut;
    if (pending) {
      visible = [...visible];
      const last = st.rawOut.at(-1);
      for (const kind of ["reasoning", "text"] as const) {
        if (!pending[kind]) continue;
        const merge =
          last?.kind === kind && last.messageId === pending.messageId && !(kind === "text" && pending.reasoning);
        // A new step after a tool has a live-only separator. Keep real
        // newlines within a growing Markdown segment intact.
        const suffix = kind === "text" && last?.kind === "tool" ? pending.text.replace(/^\n/, "") : pending[kind];
        const raw = merge ? last.text + suffix : suffix;
        const text = kind === "text" ? stripNotesCached(st, raw) : raw;
        if (merge && st.cleanedByRaw.at(-1)) visible.pop();
        if (text) visible.push({ kind, key: merge ? last.key : "live:" + kind, messageId: pending.messageId, text });
      }
    }
    grouped = groupSegments(visible, liveTail, isPinned);
  }

  // Stabilize segment identities against previous grouped result so unchanged segments keep === identity.
  const prevKey = liveTail ? "prev:live" : "prev:settled";
  const prev = st.groupedCache.get(prevKey);
  if (prev) {
    for (let i = 0; i < grouped.length; i++) {
      if (i < prev.length && sameSegment(grouped[i], prev[i])) {
        grouped[i] = prev[i];
      }
    }
  }
  st.groupedCache.set(prevKey, grouped);
  if (!isPinned && !pending) st.groupedCache.set(baseKey, grouped);
  return grouped;
}
/**
 * 迟到的上一回合消息（finalized 晚于下一条输入）挪回下一条输入之前，
 * 否则它会被算进新回合、显示在新回合的工具行下方 / Move a late-finalized message of an
 * earlier run back before the next turn's input so it is not owned by the newer turn.
 */
export function orderMessagesByRun<M extends { message_id: string; role?: string; run_id?: string; seq?: string }>(
  messages: M[],
  events: readonly DurableEvent[],
  inputRuns: Map<string, string>,
): M[] {
  if (messages.length < 2 || inputRuns.size === 0) return messages;
  const starts = getSessionTimelineProjection(events).runStarts;
  if (starts.size === 0) return messages;
  const inputs: Array<{ idx: number; seq: string; runId: string }> = [];
  let monotonic = true;
  let moveCount = 0;
  const beforeIdx = new Map<number, M[]>();
  const movedIndices = new Set<number>();
  for (let i = 0; i < messages.length; i++) {
    const m = messages[i];
    const isInputRole = m.role === "user" || m.role === "system_notification";
    const mappedRun = isInputRole ? inputRuns.get(m.message_id) : undefined;
    if (mappedRun !== undefined) {
      if (m.seq) {
        if (inputs.length > 0 && compareDecimal(m.seq, inputs[inputs.length - 1].seq) < 0) monotonic = false;
        inputs.push({ idx: i, seq: m.seq, runId: mappedRun });
      }
      continue;
    }
    // 迟到的 user 消息只在它不是窗口内已映射的回合输入时挪动 / Late user rows move only when not a mapped input here.
    const late = m.role === "assistant" || m.role === "tool" || isInputRole;
    if (!late || !m.run_id || inputs.length === 0) continue;
    const start = starts.get(m.run_id);
    if (!start) continue;
    let targetIdx = -1;
    if (monotonic) {
      let lo = 0;
      let hi = inputs.length;
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        if (compareDecimal(inputs[mid].seq, start) <= 0) lo = mid + 1;
        else hi = mid;
      }
      while (lo < inputs.length && inputs[lo].runId === m.run_id) lo++;
      if (lo < inputs.length) targetIdx = inputs[lo].idx;
    } else {
      for (let k = 0; k < inputs.length; k++) {
        if (compareDecimal(inputs[k].seq, start) > 0 && inputs[k].runId !== m.run_id) {
          targetIdx = inputs[k].idx;
          break;
        }
      }
    }
    if (targetIdx >= 0) {
      movedIndices.add(i);
      let bucket = beforeIdx.get(targetIdx);
      if (!bucket) {
        bucket = [];
        beforeIdx.set(targetIdx, bucket);
      }
      bucket.push(m);
      moveCount++;
    }
  }
  if (moveCount === 0) return messages;
  const out: M[] = [];
  for (let i = 0; i < messages.length; i++) {
    const inserted = beforeIdx.get(i);
    if (inserted) {
      for (let k = 0; k < inserted.length; k++) out.push(inserted[k]);
    }
    if (!movedIndices.has(i)) out.push(messages[i]);
  }
  return out;
}

export const hasDurableParts = (events: DurableEvent[]) => events.some((e) => e.type === "message.part");

export const CACHE_INVALIDATION_WRITE_THRESHOLD = 1024;

export function parseTurnUsage(data: Record<string, unknown> | undefined): TurnUsageSummary | null {
  if (!data?.usage || typeof data.usage !== "object" || Array.isArray(data.usage)) return null;
  const u = data.usage as Record<string, unknown>;
  if (
    typeof u.input_tokens !== "number" ||
    typeof u.output_tokens !== "number" ||
    typeof u.cache_read_tokens !== "number" ||
    typeof u.cache_hit_rate !== "number"
  ) {
    return null;
  }
  return {
    input_tokens: u.input_tokens,
    uncached_input_tokens: typeof u.uncached_input_tokens === "number" ? u.uncached_input_tokens : 0,
    output_tokens: u.output_tokens,
    cache_read_tokens: u.cache_read_tokens,
    cache_write_tokens: typeof u.cache_write_tokens === "number" ? u.cache_write_tokens : null,
    cache_hit_rate: u.cache_hit_rate,
  };
}

export function turnUsageByRun(events: DurableEvent[]): Map<string, TurnUsageSummary> {
  return getSessionTimelineProjection(events).turnUsages;
}

export const TURN_QUOTA_HINT = "这是账号级读数，包含同时段其他会话的消耗，不等于本回合单独扣除的额度。";
const QUOTA_LABELS: Record<string, string> = {
  five_hour: "5小时额度",
  seven_day: "周额度",
  seven_day_sonnet: "Sonnet 周额度",
  seven_day_opus: "Opus 周额度",
  seven_day_oauth_apps: "应用周额度",
};
const quotaFormat = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 2 });
const quotaObject = (value: unknown) => (value ?? {}) as Record<string, unknown>;
function quotaPercent(value: unknown): string {
  const w = quotaObject(value);
  return w.status === "ok" && typeof w.used_percent === "number" && w.used_percent >= 0 && w.used_percent <= 100
    ? quotaFormat.format(w.used_percent) + "%"
    : "—";
}

/** Terminal history includes settled readings; usage.get can fill them after live delivery. */
export function turnQuotaByRun(events: DurableEvent[], latest: TurnQuotaReadings = {}): Map<string, string[]> {
  const proj = getSessionTimelineProjection(events);
  const hasLatest = Object.keys(latest).length > 0;
  if (!hasLatest && proj.quotaDefaultBox.value) return proj.quotaDefaultBox.value;
  const result = new Map<string, string[]>();
  for (const [id, finished] of proj.quotaTerminal) {
    const end = latest[id] ?? (finished.data.quota_reading as Record<string, unknown> | undefined);
    const start = proj.quotaStarts.get(id)?.data;
    if (!end && !start) continue;
    const data = end ?? start;
    const windows = Array.isArray(data?.windows) ? data.windows : [];
    const lines = windows.flatMap((value: unknown) => {
      const w = quotaObject(value);
      if (typeof w.id !== "string" || !Object.hasOwn(QUOTA_LABELS, w.id)) return [];
      const delta = w.delta_percent;
      const reason =
        w.status === "reset"
          ? "窗口已重置"
          : w.status === "stale"
            ? "读数已过期"
            : w.status === "reset_unknown"
              ? "重置时间未知"
              : "缺少读数";
      const change =
        end && w.status === "ok" && typeof delta === "number" && Number.isFinite(delta) && delta >= 0
          ? "+" + quotaFormat.format(delta)
          : reason;
      return [
        QUOTA_LABELS[w.id] + " " + quotaPercent(end ? w.start : w) + "→" + quotaPercent(w.end) + "（" + change + "）",
      ];
    });
    result.set(id, lines.length ? lines : ["订阅额度：未取得读数"]);
  }
  if (!hasLatest) proj.quotaDefaultBox.value = result;
  return result;
}

export function runIdsByUserTurn(events: DurableEvent[]): Map<string, string> {
  return getSessionTimelineProjection(events).runIdsByUserTurn;
}

/** Delivery belongs to the input card, not ownership of the assistant, tools or usage. */
export function inputDeliveryByMessage(events: DurableEvent[]): Map<string, InputDelivery> {
  return getSessionTimelineProjection(events).inputDelivery;
}

/** 12300 → 12.3k；800 → 800；1.2M 同理 / Compact token counts with one decimal under 100k. */
export function fmtUsageTokens(n: number): string {
  if (!Number.isFinite(n)) return "—";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1).replace(/\.0$/, "")}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1).replace(/\.0$/, "")}k`;
  return String(Math.round(n));
}

export interface TurnUsageView {
  text: string;
  cacheInvalidated: boolean;
  inputText: string;
  cacheText: string;
  outputText: string;
}

export function formatTurnUsage(usage: TurnUsageSummary): TurnUsageView {
  const inputText = `输入 ${fmtUsageTokens(usage.input_tokens)}`;
  const hitPct = Math.round(Math.max(0, Math.min(1, usage.cache_hit_rate)) * 100);
  const writeTokens = typeof usage.cache_write_tokens === "number" ? usage.cache_write_tokens : null;
  const cacheText =
    writeTokens !== null ? `缓存读 ${hitPct}% · 写 ${fmtUsageTokens(writeTokens)}` : `缓存读 ${hitPct}%`;
  const outputText = `输出 ${fmtUsageTokens(usage.output_tokens)}`;
  const cacheInvalidated = usage.cache_read_tokens === 0 && (writeTokens ?? 0) >= CACHE_INVALIDATION_WRITE_THRESHOLD;
  return {
    text: `${inputText} · ${cacheText} · ${outputText}`,
    cacheInvalidated,
    inputText,
    cacheText,
    outputText,
  };
}

/** 126000 → 126k；1.2M 同理 / Compact token counts. */
export function fmtTokens(n: number): string {
  if (!Number.isFinite(n)) return "—";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1).replace(/\.0$/, "")}M`;
  if (n >= 1000) return `${Math.round(n / 1000)}k`;
  return String(Math.round(n));
}

/**
 * 上下文圆环的展示数据：窗口未知时不画伪百分比 / Context ring data; no fake percentage when the window is unknown.
 */
export const MIN_CONTEXT_WINDOW_TOKENS = 1_000;
export const MAX_CONTEXT_WINDOW_TOKENS = 10_000_000;

/** 解析上下文上限输入：支持纯数字或 k/K 后缀，留空返回 null 表示继承上一级。 */
export function parseContextWindowInput(
  raw: string,
): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  const m = /^([0-9]+(?:\.[0-9]+)?)\s*([kK])?$/.exec(s);
  if (!m) return { ok: false, error: "请输入正整数或带 k 后缀的数值（如 256k）" };
  const num = Number(m[1]);
  const scaled = m[2] ? num * 1000 : num;
  if (!Number.isFinite(scaled) || Math.round(scaled) !== scaled) {
    return { ok: false, error: "换算后的 token 数必须是整数" };
  }
  if (scaled < MIN_CONTEXT_WINDOW_TOKENS || scaled > MAX_CONTEXT_WINDOW_TOKENS) {
    return { ok: false, error: "范围需在 1k ~ 10M token（1000 ~ 10000000）之间" };
  }
  return { ok: true, value: scaled };
}

export function selectContextUsage(
  live: ContextUsage | undefined,
  liveSeq: string | undefined,
  snapshot: { usage: ContextUsage; revision?: string } | null,
): ContextUsage | null | undefined {
  if (!snapshot) return live;
  if (snapshot.revision && (!liveSeq || compareDecimal(snapshot.revision, liveSeq) >= 0)) return snapshot.usage;
  if (!live) return liveSeq && snapshot.revision ? undefined : snapshot.usage; // A later activation cleared the reading.
  if (!canApplyContextUsage(snapshot.usage, live)) return snapshot.usage;
  if (snapshot.revision) return live;
  return snapshot.usage.observed_at_ms > live.observed_at_ms ? snapshot.usage : live;
}

function windowSourceLabel(src?: ContextUsage["context_window_source"]): string {
  if (src === "model") return "（来自：模型设置）";
  if (src === "provider") return "（来自：供应商设置）";
  if (src === "global") return "（来自：全局默认）";
  return "";
}

export function contextRingInfo(
  u: ContextUsage | null | undefined,
): { percent: number | null; label: string; tone: "ok" | "warn" | "danger" | "unknown" } | null {
  if (!u) return null;
  const winSrc = windowSourceLabel(u.context_window_source);
  const clampNote = u.clamped && u.physical_window != null ? `（受模型上限 ${fmtTokens(u.physical_window)} 限制）` : "";
  if (u.source === "none" || typeof u.context_tokens !== "number") {
    const win = u.context_window != null ? `，共 ${fmtTokens(u.context_window)}${winSrc}${clampNote}` : "";
    return { percent: null, label: `上下文窗口：暂无数据${win}`, tone: "unknown" };
  }
  const est = u.source === "local_estimated" ? "（本地估算）" : "";
  if (u.context_window == null || u.used_percent == null) {
    return {
      percent: null,
      label: `上下文：已用约 ${fmtTokens(u.context_tokens)} token，窗口大小未知${est}`,
      tone: "unknown",
    };
  }
  const used = Math.max(0, u.used_percent);
  const left = Math.max(0, 100 - Math.round(used));
  const label = `上下文窗口：已用 ${Math.round(used)}%（剩余 ${Math.round(left)}%），已用 ${fmtTokens(u.context_tokens)} token，共 ${fmtTokens(u.context_window)}${winSrc}${clampNote}${est}${used > 100 ? "；已超出窗口" : ""}`;
  return { percent: Math.min(100, used), label, tone: used >= 90 ? "danger" : used >= 70 ? "warn" : "ok" };
}
