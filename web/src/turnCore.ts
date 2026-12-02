import type { ContextUsage, DurableEvent, TurnQuotaReadings, TurnUsageSummary } from "./types.ts";
import { canApplyContextUsage, compareDecimal } from "./stateCore.ts";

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
  if (typeof data.reason_label === "string" && data.reason_label.trim() && /[一-鿿]/.test(data.reason_label)) return data.reason_label;
  const code = typeof data.reason_code === "string" ? data.reason_code : typeof data.reason === "string" ? data.reason : "";
  if (!code) return null;
  return PREFETCH_REASON_LABELS[code] ?? "已跳过";
}

const TURN_TYPES = (t: string) =>
  t === "tool.state" || t === "message.part" || t === "context.activated" || t === "context.bridge_handoff" || t === "tier.decision" || t.startsWith("prefetch.") || t.startsWith("subagent.");

/** Group events by the input that owns the run, independent of display position. */
export function eventsByTurn(events: DurableEvent[]): Map<string, DurableEvent[]> {
  return layoutTurnEvents(events).byOwner;
}

/** An input arriving mid-run breaks the display flow, not the run's ownership. */
export function layoutTurnEvents(events: DurableEvent[], activeRunId?: string | null) {
  const sorted = [...events].sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
  const inputs = new Map<string, string>();
  const runOwners = new Map<string, string>();
  const calls = new Map<string, { owner: string; anchor: string }>();
  const byOwner = new Map<string, DurableEvent[]>();
  const byAnchor = new Map<string, DurableEvent[]>();
  const firstPartAnchor = new Map<string, string>();
  let owner = "";
  let openRun: string | undefined;
  let continuation: string | undefined;
  let textPart: { messageId: unknown; anchor: string } | undefined;
  let runningAnchor: string | undefined;
  const push = (map: Map<string, DurableEvent[]>, id: string, e: DurableEvent) => {
    if (!id) return;
    const list = map.get(id);
    if (list) list.push(e);
    else map.set(id, [e]);
  };
  for (const e of sorted) {
    const d = (e.data ?? {}) as Record<string, unknown>;
    const explicitRun = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : undefined);
    if (e.type === "input.enqueued") {
      owner = String(d.message_id ?? d.input_id ?? "");
      if (typeof d.input_id === "string") inputs.set(d.input_id, owner);
      if (openRun && owner) continuation = owner;
      continue;
    }
    if (e.type === "run.started") {
      const ids = Array.isArray(d.input_ids) ? d.input_ids.map(String) : [];
      const runOwner = ids.map((i) => inputs.get(i)).find(Boolean) ?? owner;
      openRun = explicitRun;
      continuation = textPart = undefined;
      if (openRun && runOwner) runOwners.set(openRun, runOwner);
      continue;
    }
    if (e.type === "run.finished" && explicitRun === openRun) {
      openRun = continuation = textPart = undefined;
    }
    if (!TURN_TYPES(e.type)) continue;
    const byInput = typeof d.input_id === "string" ? inputs.get(d.input_id) : undefined;
    const callId = typeof d.call_id === "string" ? d.call_id : undefined;
    const byCallInput = callId?.startsWith("prefetch-") ? inputs.get(callId.slice(9)) : undefined;
    const inlineTool = e.type === "tool.state" && callId && !callId.startsWith("prefetch");
    const inline = e.type === "message.part" || inlineTool || e.type === "context.activated" || e.type === "context.bridge_handoff" || e.type.startsWith("subagent.");
    // Some bridge tool events omit run_id. Treat them as part of the run that is open at their seq.
    const runId = explicitRun ?? (inline ? openRun : undefined);
    const byRun = runId ? runOwners.get(runId) : undefined;
    // Call IDs can be reused across runs. Keep a call's lifecycle in its first display segment.
    const callSuffix = "\u0001" + callId;
    const callKey = (runId ?? "") + callSuffix;
    const known = callId ? calls.get(callKey) ?? (runId ? undefined : [...calls.entries()].reverse().find(([k]) => k.endsWith(callSuffix))?.[1]) : undefined;
    const input = byInput ?? byCallInput;
    const who = input ?? byRun ?? known?.owner ?? (e.type === "tier.decision" && typeof d.message_id === "string" ? d.message_id : undefined) ?? owner;
    const output = e.type === "message.part" || (inlineTool && !known && !d.parent_call_id && !d.subagent_call_id) || isWindowSwitch(e);
    const inOpenRun = !!openRun && runId === openRun;
    const isText = e.type === "message.part" && d.kind !== "reasoning";
    // Keep consecutive answer chunks together so Markdown and inline notes can span chunks.
    const textAnchor = inOpenRun && isText && textPart && textPart.messageId === d.message_id ? textPart.anchor : undefined;
    const anchor = input ?? known?.anchor ?? textAnchor ?? (inline && inOpenRun ? continuation : undefined) ?? who;
    if (output && inOpenRun) textPart = isText ? { messageId: d.message_id, anchor } : undefined;
    if (callId && !calls.has(callKey)) calls.set(callKey, { owner: who, anchor });
    push(byOwner, who, e);
    push(byAnchor, anchor, e);
    if (anchor && e.type === "message.part" && typeof d.message_id === "string" && !firstPartAnchor.has(d.message_id)) {
      firstPartAnchor.set(d.message_id, anchor);
    }
    if (output && anchor && runId && runId === activeRunId) runningAnchor = anchor;
  }
  return { byOwner, byAnchor, runOwners, firstPartAnchor, runningAnchor };
}

export type GroupChildSegment =
  | { kind: "reasoning"; key: string; text: string; messageId: string }
  | { kind: "tool"; key: string; callId: string };

export type FlowSegment =
  | GroupChildSegment
  | { kind: "text"; key: string; text: string; messageId: string }
  | { kind: "report"; key: string; callId: string; text: string; images?: unknown[] }
  | { kind: "group"; key: string; callId: string; items: GroupChildSegment[] }
  | { kind: "window"; key: string; detail: string };

export const isWindowSwitch = (e: DurableEvent) => e.type === "context.activated" && e.data?.reason === "skeletal_handoff";

/** 换窗卡片的说明；桥接换窗带有原因和换窗前用量 / Card detail; bridge switches carry reason and prior usage. */
export function windowSwitchDetail(activation: DurableEvent, events: DurableEvent[]): string {
  const bridge = events.find((e) => e.type === "context.bridge_handoff" && e.data?.epoch_id === activation.data?.epoch_id);
  if (!bridge) return "";
  const why = bridge.data.reason === "force" ? "超过上限，自动换窗" : "模型记账后主动换窗";
  const tokens = Number(bridge.data.input_tokens);
  return Number.isFinite(tokens) && tokens > 0 ? `${why} · 换窗前约 ${Math.round(tokens / 1000)}k tokens` : why;
}

/** 正文里的 <note> 是账本记录，不展示；代码里的原样保留 / Inline notes are ledger records; keep ones quoted in code. */
export const stripNotes = (text: string) =>
  text.replace(/(\x60{3}[\s\S]*?(?:\x60{3}|$)|\x60[^\x60\n]*\x60)|<note\b[^<>]*\/>|<note\b[^<>]*>[\s\S]*?<\/note>|<note\s+kind=(?![\s\S]*<\/note>)[\s\S]*$/g, (_m, code?: string) => code ?? "").trimEnd();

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

export interface TurnFlowOptions {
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

export function turnFlow(events: DurableEvent[], options?: TurnFlowOptions): FlowSegment[] {
  const sorted = [...events].sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
  const out: FlowSegment[] = [];
  const seen = new Set<string>();
  const reports = new Map<string, Extract<FlowSegment, { kind: "report" }>>();
  for (const e of sorted) {
    const d = (e.data ?? {}) as Record<string, unknown>;
    if (isWindowSwitch(e)) {
      out.push({ kind: "window", key: e.seq, detail: windowSwitchDetail(e, sorted) });
      continue;
    }
    if (e.type === "message.part") {
      const kind = d.kind === "reasoning" ? "reasoning" : "text";
      const text = String(d.text ?? "");
      const last = out.at(-1);
      const messageId = String(d.message_id ?? "");
      if (last && last.kind === kind && last.messageId === messageId) last.text += text;
      else out.push({ kind, key: e.seq, text, messageId });
      continue;
    }
    if (e.type === "tool.state" && typeof d.call_id === "string" && !String(d.call_id).startsWith("prefetch")) {
      if ((typeof d.parent_call_id === "string" && d.parent_call_id) || (typeof d.subagent_call_id === "string" && d.subagent_call_id)) {
        continue;
      }
      if (d.name === "report") {
        const reportText = extractReportText(d);
        const existing = reports.get(d.call_id);
        if (existing) {
          if (reportText) existing.text = reportText;
          if (Array.isArray(d.images)) existing.images = d.images;
          continue;
        }
        seen.add(d.call_id);
        const seg: Extract<FlowSegment, { kind: "report" }> = { kind: "report", key: e.seq, callId: d.call_id, text: reportText, ...(Array.isArray(d.images) ? { images: d.images } : {}) };
        reports.set(d.call_id, seg);
        out.push(seg);
        continue;
      }
      if (seen.has(d.call_id)) continue;
      seen.add(d.call_id);
      out.push({ kind: "tool", key: e.seq, callId: d.call_id });
    }
  }
  // 分块合并完再剥离，标签可能跨块 / Strip after merging; a tag can span parts.
  const cleaned = out.flatMap<FlowSegment>((seg) => {
    if (seg.kind !== "text") return [seg];
    const text = stripNotes(seg.text);
    return text ? [{ ...seg, text }] : [];
  });
  // 连续的思考+工具调用（至少含2个工具）折叠为一组；report、正文和换窗作为分隔点。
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
  const isPinned = options?.isPinnedOutside;
  for (const seg of cleaned) {
    if ((seg.kind === "tool" || seg.kind === "reasoning") && !isPinned?.(seg)) {
      run.push(seg);
    } else {
      flushRun();
      grouped.push(seg);
    }
  }
  const tail = options?.liveTail && run.at(-1)?.kind === "reasoning" ? run.pop() : undefined;
  flushRun();
  if (tail) grouped.push(tail);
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
  const starts = new Map<string, string>();
  for (const e of events) if (e.type === "run.started" && e.run_id && !starts.has(e.run_id)) starts.set(e.run_id, e.seq);
  let out: M[] | undefined;
  for (const m of messages) {
    // 迟到的 user 消息只在它不是窗口内已映射的回合输入时挪动 / Late user rows move only when not a mapped input here.
    const late = m.role === "assistant" || m.role === "tool" || ((m.role === "user" || m.role === "system_notification") && !inputRuns.has(m.message_id));
    if (!late || !m.run_id) continue;
    const start = starts.get(m.run_id);
    if (!start) continue;
    const list: M[] = out ?? messages;
    const at = list.indexOf(m);
    const target = list.findIndex((u, i) => i < at && (u.role === "user" || u.role === "system_notification") && !!u.seq
      && compareDecimal(u.seq, start) > 0 && inputRuns.has(u.message_id) && inputRuns.get(u.message_id) !== m.run_id);
    if (target < 0) continue;
    out = [...list];
    out.splice(at, 1);
    out.splice(target, 0, m);
  }
  return out ?? messages;
}

export const hasDurableParts = (events: DurableEvent[]) => events.some((e) => e.type === "message.part");

export const CACHE_INVALIDATION_WRITE_THRESHOLD = 1024;

export function parseTurnUsage(data: Record<string, unknown> | undefined): TurnUsageSummary | null {
  if (!data || !data.usage || typeof data.usage !== "object" || Array.isArray(data.usage)) return null;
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
  const map = new Map<string, TurnUsageSummary>();
  for (const e of events) {
    if (e.type !== "run.finished") continue;
    const runId = e.run_id ?? (typeof e.data?.run_id === "string" ? e.data.run_id : "");
    if (!runId) continue;
    const usage = parseTurnUsage(e.data);
    if (usage) map.set(runId, usage);
  }
  return map;
}

export const TURN_QUOTA_HINT = "这是账号级读数，包含同时段其他会话的消耗，不等于本回合单独扣除的额度。";
const QUOTA_LABELS: Record<string, string> = {
  five_hour: "5小时额度", seven_day: "周额度", seven_day_sonnet: "Sonnet 周额度",
  seven_day_opus: "Opus 周额度", seven_day_oauth_apps: "应用周额度",
};
const quotaFormat = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 2 });
const quotaObject = (value: unknown) => (value ?? {}) as Record<string, unknown>;
function quotaPercent(value: unknown): string {
  const w = quotaObject(value);
  return w.status === "ok" && typeof w.used_percent === "number" && w.used_percent >= 0 && w.used_percent <= 100
    ? quotaFormat.format(w.used_percent) + "%" : "—";
}

/** Terminal history includes settled readings; usage.get can fill them after live delivery. */
export function turnQuotaByRun(events: DurableEvent[], latest: TurnQuotaReadings = {}): Map<string, string[]> {
  const terminal = new Map<string, DurableEvent>();
  const starts = new Map<string, DurableEvent>();
  for (const e of events) {
    if (!e.run_id) continue;
    if (e.type === "run.finished") terminal.set(e.run_id, e);
    if (e.type === "run.quota.started") starts.set(e.run_id, e);
  }
  const result = new Map<string, string[]>();
  for (const [id, finished] of terminal) {
    const end = latest[id] ?? (finished.data.quota_reading as Record<string, unknown> | undefined);
    const start = starts.get(id)?.data;
    if (!end && !start) continue;
    const data = end ?? start;
    const windows = Array.isArray(data?.windows) ? data.windows : [];
    const lines = windows.flatMap((value: unknown) => {
      const w = quotaObject(value);
      if (typeof w.id !== "string" || !Object.hasOwn(QUOTA_LABELS, w.id)) return [];
      const delta = w.delta_percent;
      const reason = w.status === "reset" ? "窗口已重置" : w.status === "stale" ? "读数已过期"
        : w.status === "reset_unknown" ? "重置时间未知" : "缺少读数";
      const change = end && w.status === "ok" && typeof delta === "number" && Number.isFinite(delta) && delta >= 0
        ? "+" + quotaFormat.format(delta) : reason;
      return [QUOTA_LABELS[w.id] + " " + quotaPercent(end ? w.start : w) + "→" + quotaPercent(w.end) + "（" + change + "）"];
    });
    result.set(id, lines.length ? lines : ["订阅额度：未取得读数"]);
  }
  return result;
}

export function runIdsByUserTurn(events: DurableEvent[]): Map<string, string> {
  const sorted = [...events].sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
  const inputs = new Map<string, string>();
  const map = new Map<string, string>();
  let owner = "";
  for (const e of sorted) {
    const d = (e.data ?? {}) as Record<string, unknown>;
    if (e.type === "input.enqueued") {
      owner = String(d.message_id ?? d.input_id ?? "");
      if (typeof d.input_id === "string") inputs.set(d.input_id, owner);
      continue;
    }
    if (e.type === "run.started") {
      const ids = Array.isArray(d.input_ids) ? (d.input_ids as unknown[]).map(String) : [];
      const runOwner = ids.map((i) => inputs.get(i)).find(Boolean) ?? owner;
      const runId = e.run_id ?? (typeof d.run_id === "string" ? d.run_id : "");
      if (runOwner && runId) map.set(runOwner, runId);
    }
  }
  return map;
}

/** Delivery belongs to the input card, not ownership of the assistant, tools or usage. */
export function inputDeliveryByMessage(events: DurableEvent[]): Map<string, { label: string; runId?: string }> {
  const byInput = new Map<string, string>();
  const status = new Map<string, { label: string; runId?: string }>();
  for (const event of [...events].sort((a, b) => compareDecimal(a.seq, b.seq))) {
    const data = event.data;
    const inputId = typeof data.input_id === "string" ? data.input_id : "";
    if (event.type === "input.enqueued" && inputId && data.role !== "system_notification") {
      const id = String(data.message_id ?? inputId);
      byInput.set(inputId, id);
      if (data.requested_delivery === "steer") status.set(id, { label: "插话 · 等待当前回合到安全边界，不停止工具" });
      else if (data.requested_delivery === "queue") status.set(id, { label: "已排队" });
    } else if (event.type === "run.started" && Array.isArray(data.input_ids)) {
      for (const input of data.input_ids) { const id = byInput.get(String(input)); if (id) status.delete(id); }
    } else if (["input.delivered", "input.uncertain", "input.cancelled"].includes(event.type)) {
      const id = byInput.get(inputId) ?? (typeof data.message_id === "string" ? data.message_id : undefined);
      if (!id) continue;
      if (event.type === "input.cancelled") status.set(id, { label: "未投递" });
      else if (event.type === "input.uncertain") status.set(id, { label: "投递未确认 · 不会自动重发", runId: event.run_id });
      else if (data.effective_at === "next_step") status.set(id, { label: "已注入当前回合", runId: event.run_id });
      else status.delete(id);
    }
  }
  return status;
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
  const cacheText = writeTokens !== null
    ? `缓存读 ${hitPct}% · 写 ${fmtUsageTokens(writeTokens)}`
    : `缓存读 ${hitPct}%`;
  const outputText = `输出 ${fmtUsageTokens(usage.output_tokens)}`;
  const cacheInvalidated =
    usage.cache_read_tokens === 0 && (writeTokens ?? 0) >= CACHE_INVALIDATION_WRITE_THRESHOLD;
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
export function parseContextWindowInput(raw: string): { ok: true; value: number | null } | { ok: false; error: string } {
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
  live: ContextUsage | undefined, liveSeq: string | undefined,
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

export function contextRingInfo(u: ContextUsage | null | undefined): { percent: number | null; label: string; tone: "ok" | "warn" | "danger" | "unknown" } | null {
  if (!u) return null;
  const winSrc = windowSourceLabel(u.context_window_source);
  const clampNote = u.clamped && u.physical_window != null ? `（受模型上限 ${fmtTokens(u.physical_window)} 限制）` : "";
  if (u.source === "none" || typeof u.context_tokens !== "number") {
    const win = u.context_window != null ? `，共 ${fmtTokens(u.context_window)}${winSrc}${clampNote}` : "";
    return { percent: null, label: `上下文窗口：暂无数据${win}`, tone: "unknown" };
  }
  const est = u.source === "local_estimated" ? "（本地估算）" : "";
  if (u.context_window == null || u.used_percent == null) {
    return { percent: null, label: `上下文：已用约 ${fmtTokens(u.context_tokens)} token，窗口大小未知${est}`, tone: "unknown" };
  }
  const used = Math.max(0, u.used_percent);
  const left = Math.max(0, 100 - Math.round(used));
  const label = `上下文窗口：已用 ${Math.round(used)}%（剩余 ${Math.round(left)}%），已用 ${fmtTokens(u.context_tokens)} token，共 ${fmtTokens(u.context_window)}${winSrc}${clampNote}${est}${used > 100 ? "；已超出窗口" : ""}`;
  return { percent: Math.min(100, used), label, tone: used >= 90 ? "danger" : used >= 70 ? "warn" : "ok" };
}
