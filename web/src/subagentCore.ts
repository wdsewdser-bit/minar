import { compareDecimal, runAppendCache, type AppendCacheEntry } from "./stateCore.ts";
import { formatElapsed } from "./runStatusCore.ts";
import type { DurableEvent, LatestReport, SubagentItem } from "./types.ts";

export function restartChildPollOnDispatch(
  event: DurableEvent,
  view: { id: string; parentId?: string; loading: boolean } | undefined,
  restart: (id: string) => void,
): void {
  if (event.type === "subagent.started" && view && !view.loading
    && view.parentId === event.stream_id && view.id === event.data.child_id) restart(view.id);
}

export function subagentEventState(previous: Record<string, unknown>, event: DurableEvent): Record<string, unknown> {
  if (event.type === "subagent.started") return { name: "subagent", state: "running" };
  if (event.type === "subagent.completed" || event.type === "subagent.failed") {
    return { name: "subagent", state: event.data.status === "failed" || event.data.status === "interrupted" || event.data.status === "paused"
      ? event.data.status : event.data.state ?? (event.type === "subagent.completed" ? "completed" : "failed") };
  }
  if (event.data.name === "subagent" && (event.data.status === "failed" || event.data.status === "interrupted" || event.data.status === "paused")) {
    return { state: event.data.status };
  }
  // The actor may settle the dispatch tool call before or after the child finishes.
  if (previous.background === true && event.data.background !== true) return { state: previous.state };
  return {};
}

interface SubagentEventsIndex {
  calls: Map<string, Record<string, unknown>>;
  startedAtByCall: Map<string, number>;
  cards: Record<string, unknown>[];
  dirtyCards: boolean;
}

const subagentIndexCache: AppendCacheEntry<SubagentEventsIndex>[] = [];

function getSubagentEventsIndex(events: readonly DurableEvent[]): {
  cards: Record<string, unknown>[];
  startedAtByCall: Map<string, number>;
} {
  const st = runAppendCache(
    subagentIndexCache,
    events,
    4,
    (): SubagentEventsIndex => ({
      calls: new Map(),
      startedAtByCall: new Map(),
      cards: [],
      dirtyCards: false,
    }),
    (idx, e) => {
      const et = e.type;
      if (et !== "tool.state" && et !== "subagent.started" && et !== "subagent.completed" && et !== "subagent.failed") {
        return;
      }
      const cid = asStr(e.data?.call_id);
      if (cid) {
        if (typeof e.at_ms === "number" && (et === "subagent.started" || (et === "tool.state" && e.data?.name === "subagent" && e.data?.state === "running"))) {
          if (!idx.startedAtByCall.has(cid)) idx.startedAtByCall.set(cid, e.at_ms);
        }
        const previous = idx.calls.get(cid) ?? {};
        idx.calls.set(cid, { ...previous, ...e.data, ...subagentEventState(previous, e) });
        idx.dirtyCards = true;
      }
    },
  );
  if (st.dirtyCards) {
    const latest = new Map<unknown, Record<string, unknown>>();
    for (const [callId, card] of st.calls) {
      if (card.name !== "subagent") continue;
      const key = asStr(card.child_id) ?? callId;
      latest.delete(key);
      latest.set(key, card);
    }
    st.cards = [...latest.values()];
    st.dirtyCards = false;
  }
  return { cards: st.cards, startedAtByCall: st.startedAtByCall };
}

export function isChildToolEvent(e: DurableEvent): boolean {
  if (e.type !== "tool.state") return false;
  const d = (e.data ?? {}) as Record<string, unknown>;
  return (typeof d.parent_call_id === "string" && d.parent_call_id.length > 0)
    || (typeof d.subagent_call_id === "string" && d.subagent_call_id.length > 0);
}

const STATE_LABELS: Record<string, string> = {
  running: "运行中",
  completed: "完成",
  failed: "失败",
  cancelled: "已取消",
  interrupted: "已中断",
  paused: "被中断（未完成）",
};

export function subagentStateLabel(state: string | undefined): string {
  return STATE_LABELS[state ?? "running"] ?? (state || "运行中");
}

/** 给人看的耗时：一分钟以上按分、时 / Human duration; minutes and hours past one minute. */
export function formatDurationMs(ms: number): string {
  if (ms >= 60_000) return formatElapsed(ms / 1000);
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${ms} ms`;
}

export function formatSubagentDuration(item: Pick<SubagentItem, "state" | "duration_ms" | "started_at_ms">, now: number): string {
  if (item.state === "running" && typeof item.started_at_ms === "number") {
    const ms = Math.max(Number(item.duration_ms ?? 0), now - item.started_at_ms);
    return "已 " + formatElapsed(ms / 1000);
  }
  return typeof item.duration_ms === "number" ? formatDurationMs(item.duration_ms) : "";
}

/** 列表与徽标共用的口径 / One source for the list header and the badge. */
export function splitSubagents(items: readonly SubagentItem[]): { running: SubagentItem[]; finished: SubagentItem[] } {
  const running: SubagentItem[] = [];
  const finished: SubagentItem[] = [];
  for (const item of items) (item.state === "running" ? running : finished).push(item);
  return { running, finished };
}

function asStr(v: unknown): string | undefined {
  return typeof v === "string" && v.length > 0 ? v : undefined;
}

export function mergeSubagentItems(
  serverItems: readonly SubagentItem[],
  sessionEvents: readonly DurableEvent[],
  idle: boolean,
): SubagentItem[] {
  const byKey = new Map<string, SubagentItem>();
  const keyOrder: string[] = [];
  const callToKey = new Map<string, string>();

  for (const raw of serverItems) {
    const key = raw.child_id || raw.call_id || "";
    if (!key) continue;
    const item: SubagentItem = { ...raw, child_session: raw.child_session !== false };
    byKey.set(key, item);
    keyOrder.push(key);
    if (item.call_id) callToKey.set(item.call_id, key);
  }

  const { cards, startedAtByCall } = getSubagentEventsIndex(sessionEvents);

  for (const card of cards) {
    const callId = asStr(card.call_id);
    const childId = asStr(card.child_id);
    const mappedKey = (childId && byKey.has(childId) ? childId : undefined)
      ?? (callId ? callToKey.get(callId) : undefined)
      ?? childId
      ?? callId;
    if (!mappedKey) continue;

    let existing = byKey.get(mappedKey);
    if (existing?.call_id && callId && existing.call_id !== callId) {
      const cardStart = startedAtByCall.get(callId);
      // 服务端记录的派发更新时忽略旧事件；否则旧派发的时间和错误不能带到新派发 / Skip stale calls; never carry an older call's outcome forward.
      if (cardStart !== undefined && cardStart < (existing.started_at_ms ?? 0)) continue;
      existing = { ...existing, state: "running", started_at_ms: undefined, finished_at_ms: undefined, duration_ms: undefined, error: undefined, timed_out: undefined, partial: undefined };
    }
    const cardState = String(card.state ?? "running");
    const mergedState = existing && existing.state !== "running" && cardState === "running"
      ? existing.state
      : cardState;
    const merged: SubagentItem = {
      child_id: childId ?? existing?.child_id ?? "",
      name: asStr(card.subagent_name) ?? existing?.name,
      task_summary: asStr(card.task_summary) ?? existing?.task_summary,
      call_id: callId ?? existing?.call_id,
      child_session: card.child_session === true || existing?.child_session === true,
      state: mergedState,
      background: typeof card.background === "boolean" ? card.background : existing?.background,
      tier: asStr(card.tier) ?? existing?.tier,
      provider: asStr(card.provider) ?? existing?.provider,
      model: asStr(card.model) ?? existing?.model,
      actual_model: asStr(card.actual_model) ?? existing?.actual_model,
      trigger: asStr(card.trigger) ?? existing?.trigger,
      trigger_reason: asStr(card.trigger_reason) ?? existing?.trigger_reason,
      brief: asStr(card.brief) ?? existing?.brief,
      readonly: typeof card.readonly === "boolean" ? card.readonly : existing?.readonly,
      automatic: typeof card.automatic === "boolean" ? card.automatic : existing?.automatic,
      started_at_ms: existing?.started_at_ms ?? (callId ? startedAtByCall.get(callId) : undefined) ?? (typeof card.started_at_ms === "number" ? card.started_at_ms : undefined),
      finished_at_ms: existing?.finished_at_ms,
      duration_ms: typeof card.duration_ms === "number" ? card.duration_ms : existing?.duration_ms,
      timed_out: typeof card.timed_out === "boolean" ? card.timed_out : existing?.timed_out,
      partial: typeof card.partial === "boolean" ? card.partial : existing?.partial,
      error: asStr(card.error) ?? existing?.error,
      latest_report: existing?.latest_report,
    };
    if (!byKey.has(mappedKey)) keyOrder.push(mappedKey);
    byKey.set(mappedKey, merged);
    if (merged.call_id) callToKey.set(merged.call_id, mappedKey);
  }

  const list = keyOrder.map((k) => {
    const item = byKey.get(k)!;
    return idle && !item.background && item.state === "running" ? { ...item, state: "interrupted" } : item;
  });
  return list.sort((a, b) => (b.started_at_ms ?? 0) - (a.started_at_ms ?? 0));
}

export function mergeChildEvents(
  existing: readonly DurableEvent[],
  incoming: readonly DurableEvent[],
): DurableEvent[] {
  if (incoming.length === 0) return [...existing];
  // Fast path: existing and incoming are disjoint and sorted in ascending seq order.
  if (existing.length > 0) {
    const lastExistingSeq = existing[existing.length - 1].seq ?? "0";
    if (compareDecimal(incoming[0].seq ?? "0", lastExistingSeq) > 0) {
      let sorted = true;
      for (let i = 1; i < incoming.length; i++) {
        if (compareDecimal(incoming[i - 1].seq ?? "0", incoming[i].seq ?? "0") >= 0) {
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
    byKey.set(k, e);
  }
  const values = [...byKey.values()];
  for (let i = 1; i < values.length; i++) {
    if (compareDecimal(values[i - 1].seq ?? "0", values[i].seq ?? "0") > 0) {
      return values.sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
    }
  }
  return values;
}

/** 子会话里点开的工具：把按需取回的完整字段合回对应事件 / Merge on-demand tool content into the child view's events. */
export function applyChildToolContent(
  events: readonly DurableEvent[],
  seq: string,
  fields: Record<string, unknown>,
): DurableEvent[] {
  return events.map((event) => event.type === "tool.state" && event.seq === seq && event.data?.replay_content_deferred === true
    ? { ...event, data: { ...event.data, ...fields, replay_content_deferred: false } } : event);
}

/** 整体替换子会话事件时，沿用已取回完整内容的工具事件 / Keep loaded tool content when replacing the child view's events. */
export function carryLoadedToolContent(previous: readonly DurableEvent[], next: DurableEvent[]): DurableEvent[] {
  const loaded = new Map<string, DurableEvent>();
  for (const e of previous) if (e.type === "tool.state" && e.data?.replay_content_deferred === false && e.event_id) loaded.set(e.event_id, e);
  if (loaded.size === 0) return next;
  return next.map((e) => e.type === "tool.state" && e.data?.replay_content_deferred === true ? loaded.get(e.event_id) ?? e : e);
}

export interface ChildNote {
  seq: string;
  content: string;
  taskKey?: string;
  status?: string;
  kind?: string;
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
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  modelLabel?: string;
  lastSeq: string;
  /** 续用之前的各轮，按时间顺序 / Rounds before the latest resume, oldest first. */
  earlier: ChildSessionViewData[];
  /** 整个子会话最近一条成功汇报 / Latest completed report across all rounds. */
  latestReport?: LatestReport;
}

/** 子会话里最近一条成功的 report（文字与附图）/ The latest completed report in a child session. */
export function latestChildReport(events: readonly DurableEvent[]): LatestReport | undefined {
  let best: { seq: string; report: LatestReport } | undefined;
  for (const e of events) {
    const d = (e.data ?? {}) as Record<string, unknown>;
    if (e.type !== "tool.state" || d.name !== "report" || d.state !== "completed") continue;
    const args = d.arguments && typeof d.arguments === "object" ? (d.arguments as Record<string, unknown>) : {};
    const text = typeof args.text === "string" ? args.text.trim() : "";
    if (!text) continue;
    if (best && compareDecimal(e.seq ?? "0", best.seq) <= 0) continue;
    best = { seq: e.seq ?? "0", report: { text, images: Array.isArray(d.images) ? d.images : [], at_ms: typeof e.at_ms === "number" ? e.at_ms : undefined } };
  }
  return best?.report;
}

function ensureChildSorted(events: readonly DurableEvent[]): readonly DurableEvent[] {
  for (let i = 1; i < events.length; i++) {
    if (compareDecimal(events[i - 1].seq ?? "0", events[i].seq ?? "0") > 0) {
      return [...events].sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
    }
  }
  return events;
}

interface ChildRoundAcc {
  taskText: string;
  toolEvents: DurableEvent[];
  partText: string;
  partReasoning: string;
  finalizedAssistant: string;
  finalizedReasoning: string;
  finalizedReasoningDeferred: boolean;
  notes: ChildNote[];
  finished: boolean;
  terminalStatus?: string;
  terminalReason?: string;
  modelLabel?: string;
  lastSeq: string;
}

function createChildRoundAcc(): ChildRoundAcc {
  return {
    taskText: "",
    toolEvents: [],
    partText: "",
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
  if (e.seq && compareDecimal(e.seq, acc.lastSeq) > 0) acc.lastSeq = e.seq;
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "session.created" || e.type === "run.started") {
    const tier = asStr(d.active_tier) ?? asStr(d.tier);
    const model = asStr(d.model);
    if (tier || model) acc.modelLabel = [tier, model].filter(Boolean).join(" · ");
  } else if (e.type === "input.enqueued") {
    if (!acc.taskText && typeof d.text === "string" && d.text.trim()) acc.taskText = d.text;
  } else if (e.type === "message.finalized") {
    if (d.role === "user") {
      if (typeof d.text === "string" && d.text.trim()) acc.taskText = d.text;
    } else if (d.role === "assistant") {
      if (typeof d.text === "string") acc.finalizedAssistant = d.text;
      if (typeof d.reasoning === "string" && d.reasoning.trim()) acc.finalizedReasoning = d.reasoning;
      if (d.reasoning_deferred !== undefined) acc.finalizedReasoningDeferred = d.reasoning_deferred === true;
      const actual = asStr(d.actual_model);
      if (actual) acc.modelLabel = actual;
    }
  } else if (e.type === "message.part") {
    if (typeof d.text === "string") {
      if (d.kind === "reasoning") acc.partReasoning += d.text;
      else acc.partText += d.text;
    }
  } else if (e.type === "tool.state") {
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
    if (reason && !acc.terminalReason && reason !== "completed" && reason !== "succeeded") acc.terminalReason = reason;
  }
}

function finalizeChildRound(acc: ChildRoundAcc): ChildSessionViewData {
  const settledTools = acc.finished
    ? acc.toolEvents.map(e => (e.data?.state ?? "running") === "running" ? { ...e, data: { ...e.data, state: "interrupted" } } : e)
    : [...acc.toolEvents];
  return {
    taskText: acc.taskText,
    toolEvents: settledTools,
    reasoningText: acc.finalizedReasoning || acc.partReasoning,
    reasoningDeferred: acc.finalizedReasoningDeferred || undefined,
    assistantText: acc.finalizedAssistant || acc.partText,
    notes: [...acc.notes],
    finished: acc.finished,
    terminalStatus: acc.terminalStatus,
    terminalReason: acc.terminalReason,
    modelLabel: acc.modelLabel,
    lastSeq: acc.lastSeq,
    earlier: [],
  };
}

interface ChildViewAcc {
  ended: boolean;
  lastSeq: string;
  outOfOrder: boolean;
  earlierViews: ChildSessionViewData[];
  currentAcc: ChildRoundAcc;
  bestReport: { seq: string; report: LatestReport } | undefined;
}

const childViewCache: AppendCacheEntry<ChildViewAcc>[] = [];

export function buildChildSessionView(events: readonly DurableEvent[]): ChildSessionViewData {
  if (events.length === 0) {
    return { ...finalizeChildRound(createChildRoundAcc()), earlier: [], latestReport: undefined };
  }
  const st = runAppendCache(
    childViewCache,
    events,
    2,
    (): ChildViewAcc => ({
      ended: false,
      lastSeq: "0",
      outOfOrder: false,
      earlierViews: [],
      currentAcc: createChildRoundAcc(),
      bestReport: undefined,
    }),
    (acc, e) => {
      if (acc.outOfOrder) return;
      const seq = e.seq ?? "0";
      if (compareDecimal(seq, acc.lastSeq) < 0) {
        acc.outOfOrder = true;
        return;
      }
      acc.lastSeq = seq;
      const opens = e.type === "run.started" || e.type === "input.enqueued"
        || (e.type === "message.finalized" && e.data?.role === "user");
      if (acc.ended && opens) {
        const sealed = finalizeChildRound(acc.currentAcc);
        if (acc.earlierViews.length > 0) sealed.modelLabel ??= acc.earlierViews[acc.earlierViews.length - 1].modelLabel;
        acc.earlierViews.push(sealed);
        acc.currentAcc = createChildRoundAcc();
        acc.ended = false;
      }
      applyChildRoundEvent(acc.currentAcc, e);
      if (e.type === "run.finished") acc.ended = true;
      const d = (e.data ?? {}) as Record<string, unknown>;
      if (e.type === "tool.state" && d.name === "report" && d.state === "completed") {
        const args = d.arguments && typeof d.arguments === "object" ? (d.arguments as Record<string, unknown>) : {};
        const text = typeof args.text === "string" ? args.text.trim() : "";
        if (text && (!acc.bestReport || compareDecimal(seq, acc.bestReport.seq) > 0)) {
          acc.bestReport = { seq, report: { text, images: Array.isArray(d.images) ? d.images : [], at_ms: typeof e.at_ms === "number" ? e.at_ms : undefined } };
        }
      }
    },
  );
  if (!st.outOfOrder) {
    const latest = finalizeChildRound(st.currentAcc);
    if (st.earlierViews.length > 0) latest.modelLabel ??= st.earlierViews[st.earlierViews.length - 1].modelLabel;
    return { ...latest, earlier: st.earlierViews, latestReport: st.bestReport?.report };
  }
  const sorted = ensureChildSorted(events);
  // 每次续用都以结束后的一条新任务开头；顶层字段只描述最新一轮 / Each resume opens with a new task after a finished run.
  const rounds: DurableEvent[][] = [[]];
  let ended = false;
  for (const e of sorted) {
    const opens = e.type === "run.started" || e.type === "input.enqueued"
      || (e.type === "message.finalized" && e.data?.role === "user");
    if (ended && opens) {
      rounds.push([]);
      ended = false;
    }
    rounds[rounds.length - 1].push(e);
    if (e.type === "run.finished") ended = true;
  }
  const views = rounds.map(buildRound);
  for (let i = 1; i < views.length; i++) views[i].modelLabel ??= views[i - 1].modelLabel;
  const latest = views.pop()!;
  return { ...latest, earlier: views, latestReport: latestChildReport(sorted) };
}

function buildRound(sorted: readonly DurableEvent[]): ChildSessionViewData {
  let taskText = "";
  const toolEvents: DurableEvent[] = [];
  let partText = "";
  let partReasoning = "";
  let finalizedAssistant = "";
  let finalizedReasoning = "";
  let finalizedReasoningDeferred = false;
  const notes: ChildNote[] = [];
  let finished = false;
  let terminalStatus: string | undefined;
  let terminalReason: string | undefined;
  let modelLabel: string | undefined;
  let lastSeq = "0";

  for (const e of sorted) {
    if (e.seq && compareDecimal(e.seq, lastSeq) > 0) lastSeq = e.seq;
    const d = (e.data ?? {}) as Record<string, unknown>;
    if (e.type === "session.created" || e.type === "run.started") {
      const tier = asStr(d.active_tier) ?? asStr(d.tier);
      const model = asStr(d.model);
      if (tier || model) modelLabel = [tier, model].filter(Boolean).join(" · ");
    } else if (e.type === "input.enqueued") {
      if (!taskText && typeof d.text === "string" && d.text.trim()) taskText = d.text;
    } else if (e.type === "message.finalized") {
      if (d.role === "user") {
        if (typeof d.text === "string" && d.text.trim()) taskText = d.text;
      } else if (d.role === "assistant") {
        if (typeof d.text === "string") finalizedAssistant = d.text;
        if (typeof d.reasoning === "string" && d.reasoning.trim()) finalizedReasoning = d.reasoning;
        if (d.reasoning_deferred !== undefined) finalizedReasoningDeferred = d.reasoning_deferred === true;
        const actual = asStr(d.actual_model);
        if (actual) modelLabel = actual;
      }
    } else if (e.type === "message.part") {
      if (typeof d.text === "string") {
        if (d.kind === "reasoning") partReasoning += d.text;
        else partText += d.text;
      }
    } else if (e.type === "tool.state") {
      toolEvents.push(e);
    } else if (e.type === "note.recorded") {
      const note = childNote(e);
      if (note) notes.push(note);
    } else if (e.type === "error.recorded") {
      const msg = asStr(d.message_key) ?? asStr(d.message);
      if (msg) terminalReason = msg;
    } else if (e.type === "run.finished") {
      finished = true;
      terminalStatus = asStr(d.status) ?? terminalStatus;
      const reason = asStr(d.reason);
      if (reason && !terminalReason && reason !== "completed" && reason !== "succeeded") terminalReason = reason;
    }
  }

  // 回合已结束仍停在运行中的工具是被中断的（如宿主重启）；后到的终态事件仍会覆盖 /
  // Tools still running after the run ended were interrupted (e.g. host restart); later terminal events still win.
  const settledTools = finished
    ? toolEvents.map(e => (e.data?.state ?? "running") === "running" ? { ...e, data: { ...e.data, state: "interrupted" } } : e)
    : toolEvents;

  return {
    taskText,
    toolEvents: settledTools,
    reasoningText: finalizedReasoning || partReasoning,
    reasoningDeferred: finalizedReasoningDeferred || undefined,
    assistantText: finalizedAssistant || partText,
    notes,
    finished,
    terminalStatus,
    terminalReason,
    modelLabel,
    lastSeq,
    earlier: [],
  };
}

export function hasRunningSubagent(items: readonly SubagentItem[]): boolean {
  return items.some((item) => item.state === "running");
}

export function shouldPollSubagents(open: boolean, items: readonly SubagentItem[]): boolean {
  return open && hasRunningSubagent(items);
}

export class SubagentRefreshGate {
  private readonly inFlight = new Set<string>();
  tryEnter(sessionId: string): boolean {
    if (!sessionId || this.inFlight.has(sessionId)) return false;
    this.inFlight.add(sessionId);
    return true;
  }
  leave(sessionId: string): void {
    this.inFlight.delete(sessionId);
  }
  isInFlight(sessionId: string): boolean {
    return this.inFlight.has(sessionId);
  }
}

/** 子会话记录弹窗的状态 / State of the child session dialog. */
export interface ChildViewState { id: string; parentId?: string; loading: boolean; loadingMore?: boolean; events: DurableEvent[]; error?: string }

/**
 * 打开或刷新子会话。同一个子会话已有内容时保留它、只标记正在补载；不能先清空再读，
 * 否则读失败就什么都不剩。
 * Open or refresh a child session. Content already shown for the same child stays and is only
 * marked as loading more; clearing first would leave nothing when the read fails.
 */
export function childViewOpening(previous: ChildViewState | undefined, id: string, parentId?: string): ChildViewState {
  if (previous?.id === id && previous.events.length > 0) return { id, parentId, loading: false, loadingMore: true, events: previous.events };
  return { id, parentId, loading: true, events: [] };
}

/** 读取失败：已显示的部分留着，只记下错误 / A failed read keeps what is shown and records the error. */
export function childViewLoadFailed(previous: ChildViewState | undefined, id: string, parentId: string | undefined, error: string): ChildViewState {
  return { id, parentId, loading: false, events: previous?.id === id ? previous.events : [], error };
}
