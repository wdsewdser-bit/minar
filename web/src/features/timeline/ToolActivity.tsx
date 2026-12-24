import { createContext, createEffect, createMemo, createSignal, For, onCleanup, Show, useContext } from "solid-js";
import { AgentAvatar } from "../../components/AgentAvatar.tsx";
import { Fold } from "../../components/Fold.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { Icon } from "../../components/ui.tsx";
import { isFoldOpen } from "../../lib/foldState.ts";
import { formatDuration, formatElapsed } from "../../lib/format/time.ts";
import { stateLabel } from "../../lib/labels.ts";
import { toolDisplayName, toolVerb } from "../../lib/toolNames.ts";
import { visibleClock } from "../../lib/visibility.ts";
import type { DurableEvent, SubagentItem } from "../../types.ts";
import { ChatImageThumbs, chatImagePreviewOn } from "../attachments/ChatImagePreview.tsx";
import { prefetchReasonLabel } from "./prefetch.ts";
import { subagentEventState } from "./toolCalls.ts";
import { formatToolDisplay, formatToolOutput } from "./toolOutput.ts";
import { timelineMark } from "./toolTimeline.ts";

type Rec = Record<string, unknown>;
export const ChildSessionOpener = createContext<(id: string) => void>();
export const ToolContentReader = createContext<(sessionId: string, seq: string) => Promise<void>>();
/** 子代理列表里的最新信息和走表时间，时间线行用 / Live list data and a clock for timeline subagent rows. */
export interface SubagentLiveInfo {
  lookup: (childId?: string, callId?: string) => SubagentItem | undefined;
  now: () => number;
}
export const SubagentLive = createContext<SubagentLiveInfo>();
/** 预取按 input_id 只建一张卡；兼容 call_id='prefetch-'+input_id / One prefetch card per input id. */
const prefetchKey = (d: Rec) => "prefetch-" + String(d.input_id ?? String(d.call_id ?? "").replace(/^prefetch-/, ""));
function mergePrefetch(calls: Map<string, Rec>, e: DurableEvent) {
  const d = e.data as Rec;
  const key = prefetchKey(d);
  const cur: Rec = calls.get(key) ?? { name: "prefetch", call_id: d.call_id ?? key, phases: {} as Record<string, Rec> };
  if (e.type === "prefetch.timing") {
    if (d.action === "pass" && !cur.final) cur.final = { action: "pass", authoritative: true };
    else if (!calls.has(key)) return;
    if (typeof d.decision_api_ms === "number") cur.decision_api_ms = d.decision_api_ms;
    if (typeof d.resolved_path === "string") cur.resolved_path = d.resolved_path;
  }
  if (e.type === "prefetch.progress") {
    const phase = String(d.phase ?? "local");
    const phases = { ...(cur.phases as Record<string, Rec>) };
    phases[phase] = { ...phases[phase], ...d };
    if (d.stages) cur.stages = d.stages;
    Object.assign(cur, {
      phases,
      phase,
      state: d.state ?? "running",
      skippable: d.skippable,
      started_at_ms: d.started_at_ms ?? cur.started_at_ms,
      duration_ms: d.duration_ms ?? cur.duration_ms,
      call_id: d.call_id ?? cur.call_id,
      rationale: d.rationale ?? cur.rationale,
    });
  }
  if (e.type === "prefetch.completed" || e.type === "prefetch.timeout") {
    cur.final = {
      ...d,
      action: e.type === "prefetch.timeout" ? (d.action ?? "skipped") : d.action,
      timeout: e.type === "prefetch.timeout",
    };
    cur.skippable = false;
    if (typeof d.duration_ms === "number" && cur.duration_ms === undefined) cur.duration_ms = d.duration_ms;
  }
  if (e.type === "prefetch.cost_estimate") cur.cost = (d.estimate as Rec | undefined) ?? d;
  if (e.type === "prefetch.auto_off") cur.auto_off = d;
  calls.set(key, cur);
}

/** The state of every tool call, prefetch and model choice in these events, under an id that never changes. */
function toolCalls(events: DurableEvent[]): Map<string, Rec> {
  const calls = new Map<string, Rec>();
  for (const e of events) {
    if (e.type === "tier.decision" && e.data.reason !== "explicit_selection") {
      calls.set(`tier-${String(e.data.input_id ?? e.gseq)}`, { name: "tier", ...e.data });
    }
    if (e.type.startsWith("prefetch.")) {
      mergePrefetch(calls, e);
      continue;
    }
    if (
      e.type === "tool.state" &&
      ((typeof e.data.parent_call_id === "string" && e.data.parent_call_id) ||
        (typeof e.data.subagent_call_id === "string" && e.data.subagent_call_id))
    ) {
      continue;
    }
    if (
      (e.type === "tool.state" ||
        e.type === "subagent.started" ||
        e.type === "subagent.completed" ||
        e.type === "subagent.failed") &&
      typeof e.data.call_id === "string"
    ) {
      const previous = { ...calls.get(e.data.call_id) };
      if (e.data.replay_content_deferred === true || e.data.replay_content_deferred === false) {
        delete previous.output;
        delete previous.display;
        delete previous.error;
      }
      calls.set(e.data.call_id, {
        ...previous,
        ...e.data,
        ...subagentEventState(previous, e),
        ...(e.type === "tool.state" &&
        (e.data.replay_content_deferred !== undefined || "output" in e.data || "display" in e.data || "error" in e.data)
          ? {
              replayContent:
                e.data.replay_content_deferred === true ? { sessionId: e.stream_id, seq: e.seq } : undefined,
            }
          : {}),
      });
    }
  }
  return calls;
}
export const toolActivity = (events: DurableEvent[]) => [...toolCalls(events).values()];

/** A tool that did not report a state yet is at work. */
const toolStateLabel = (state: unknown) => {
  const name = String(state ?? "running");
  return name === "running" ? "进行中" : stateLabel(name);
};

// Only the host receipt is authoritative. Scripts may return arbitrary look-alike JSON.
function runCodeHint(tool: Rec): string {
  if (tool.name !== "run_code" || (tool.state !== "completed" && tool.state !== "failed")) return "";
  const receipt = (tool.h_summary as Rec | undefined)?.receipt as Rec | undefined;
  if (!receipt) return "";
  const parts: string[] = [];
  for (const step of Array.isArray(receipt.steps) ? receipt.steps : []) {
    const name = step?.tool === "bash" ? "命令" : step?.tool === "verify_targets" ? "定向验证" : "";
    if (!name) continue;
    switch (step.status) {
      case "failed":
        parts.push(name + "曾失败" + (Number.isInteger(step.exit_code) ? `（退出码 ${step.exit_code}）` : ""));
        break;
      case "timed_out":
        parts.push(name + "曾超时");
        break;
      case "cancelled":
        parts.push(name + "曾取消");
        break;
      case "host_error":
        parts.push(name + "调用出错");
        break;
      case "no_match":
        parts.push(name + "未命中");
        break;
      case "incomplete":
        parts.push(name + "不完整");
        break;
      default:
        continue;
    }
    break;
  }
  if (receipt.preflight === "failed") parts.push("预检失败");
  const writes = receipt.applied_writes;
  if (
    (tool.state === "failed" || parts.length > 0) &&
    typeof writes === "number" &&
    Number.isSafeInteger(writes) &&
    writes > 0
  ) {
    parts.push(`已写入 ${writes} 次`);
  }
  if (receipt.preflight === "skipped") parts.push("预检已跳过");
  if (receipt.preflight === "not_run") parts.push("预检未运行");
  return parts.join(" · ");
}

function subagentSummary(tool: Record<string, unknown>): string {
  const parts: string[] = [];
  if (typeof tool.tier === "string") parts.push(tool.tier);
  if (typeof tool.model === "string" && tool.model.length > 0) parts.push(tool.model);
  if (tool.automatic === true)
    parts.push(
      tool.trigger === "prefetch" || String(tool.trigger_reason ?? "").includes("预取") ? "预取调查" : "防滑坡",
    );
  return parts.join(" · ");
}

function usageLabel(usage: unknown): string | null {
  if (!usage || typeof usage !== "object") return null;
  const u = usage as Record<string, unknown>;
  const input = typeof u.input_tokens === "number" ? u.input_tokens : null;
  const output = typeof u.output_tokens === "number" ? u.output_tokens : null;
  if (input === null && output === null) return null;
  return `用量：输入 ${input ?? 0} · 输出 ${output ?? 0} tokens`;
}

/** 摘要行只取首个非空行 / One-line preview from the first non-empty line. */
export function firstLine(value: unknown): string {
  const line =
    String(value ?? "")
      .split(/\r?\n/)
      .map((l) => l.trim())
      .find(Boolean) ?? "";
  return line.length > 90 ? line.slice(0, 90) + "…" : line;
}

/** 摘要行里的 **粗体** 只留文字 / Drop bold markers from a one-line preview. */
const plainLine = (line: string) =>
  line
    .replace(/\*\*([^*]+?)\*\*/g, "$1")
    .replace(/\*\*/g, "")
    .trim();

const RATIONALE_PREFIX = /^\s*操作说明\s*[:：]\s*/;
export const cleanRationale = (value: unknown): string => firstLine(value).replace(RATIONALE_PREFIX, "");

const PATH_LABELS: Record<string, string> = {
  local: "本地定位",
  subagent: "只读调查",
  pass: "未注入",
  skipped: "已跳过",
  fallback: "回退主对话",
};
const COST_SKIP_CODES = new Set(["main_not_dearer", "non_positive_net", "unknown_price"]);
const stagesFor = (tool: Rec) => ((tool.final as Rec | undefined)?.stages ?? tool.stages) as Rec | undefined;
const phaseMap = (tool: Rec) => (tool.phases as Record<string, Rec> | undefined) ?? {};
// Old events put a cost skip on the local phase. Treat it as an agent skip on replay.
function legacyCostSkip(tool: Rec): Rec | undefined {
  const local = phaseMap(tool).local;
  return local?.state === "skipped" && COST_SKIP_CODES.has(String(local.reason_code ?? local.reason))
    ? local
    : undefined;
}
const hitLabel = (count: number) => (count === 0 ? "未命中" : `命中 ${count} 段`);
function prefetchStages(tool: Rec): { label: string; text: string }[] {
  const stages = stagesFor(tool),
    phases = phaseMap(tool),
    legacy = legacyCostSkip(tool);
  const rows: { label: string; text: string }[] = [];
  if (typeof stages?.exact_slices === "number" || legacy) {
    rows.push({
      label: "精确定位",
      text: hitLabel(typeof stages?.exact_slices === "number" ? stages.exact_slices : 0),
    });
  } else if (phases.exact || phases.local) {
    const p = phases.exact ?? phases.local;
    rows.push({
      label: "精确定位",
      text: [toolStateLabel(p.state), typeof p.duration_ms === "number" ? `${p.duration_ms} ms` : null]
        .filter(Boolean)
        .join(" · "),
    });
  }
  if (typeof stages?.ranked_slices === "number") rows.push({ label: "排名定位", text: hitLabel(stages.ranked_slices) });
  if (COST_SKIP_CODES.has(String(stages?.subagent_cost_reason))) {
    rows.push({ label: "子代理", text: `因成本跳过（${stages!.subagent_cost_reason}）` });
  } else if (legacy) {
    rows.push({ label: "子代理", text: `因成本跳过（${prefetchReasonLabel(legacy)}）` });
  } else if (phases.agent) {
    const p = phases.agent;
    rows.push({
      label: "子代理",
      text: [
        toolStateLabel(p.state),
        prefetchReasonLabel(p),
        typeof p.duration_ms === "number" ? `${p.duration_ms} ms` : null,
      ]
        .filter(Boolean)
        .join(" · "),
    });
  }
  return rows;
}
/** 预取一行摘要：权威终态优先，阶段只在运行中显示 / Authoritative outcome wins; phases only while running. */
export function prefetchSummary(tool: Rec): string {
  const final = tool.final as Rec | undefined;
  const ms =
    typeof tool.decision_api_ms === "number" && tool.decision_api_ms > 0 ? ` · 决策 ${tool.decision_api_ms}ms` : "";
  if (final) {
    const slices = Array.isArray(final.slices) ? final.slices.length : 0;
    if (final.timeout) return "超时，继续主对话" + ms;
    if (final.action === "prefetch") return (slices ? `已注入 ${slices} 段代码` : "证据已就绪") + ms;
    if (final.action === "pass") {
      if (
        typeof stagesFor(tool)?.exact_slices === "number" ||
        legacyCostSkip(tool) ||
        final.reason_code === "no_evidence"
      )
        return "未注入预取证据" + ms;
      return "不需要" + ms;
    }
    return (prefetchReasonLabel(final) ?? "已跳过") + ms;
  }
  const stage = prefetchStages(tool).at(-1);
  return stage
    ? `${tool.phase === "agent" && tool.state === "running" ? "子代理调查" : stage.label} · ${stage.text}`
    : `精确定位 · ${toolStateLabel(tool.state)}`;
}

function PrefetchBody(props: { tool: Rec }) {
  const final = () => props.tool.final as Rec | undefined;
  const slices = () => (Array.isArray(final()?.slices) ? (final()!.slices as Rec[]) : []);
  const stages = () => prefetchStages(props.tool);
  const cost = () => props.tool.cost as Rec | undefined;
  const autoOff = () => props.tool.auto_off as Rec | undefined;
  return (
    <div class="fold-body prefetch-body">
      <Show
        when={slices().length > 0}
        fallback={
          <p class="muted">
            {final() ? (final()!.action === "prefetch" ? "证据已注入，未列出代码段" : "没有注入代码") : "定位中…"}
          </p>
        }
      >
        <ul class="prefetch-slices">
          <For each={slices()}>
            {(sl) => (
              <li>
                <Icon name="file" size={13} />
                <span class="mono">{String(sl.path ?? "")}</span>
                <span class="muted mono">
                  {sl.start_line != null ? `第 ${sl.start_line}–${sl.end_line ?? sl.start_line} 行` : ""}
                </span>
                <Show when={sl.reason && /[\u4e00-\u9fff]/.test(String(sl.reason))}>
                  <span class="muted">{String(sl.reason)}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <dl class="facts">
        <For each={stages()}>
          {(stage) => (
            <>
              <dt>{stage.label}</dt>
              <dd>{stage.text}</dd>
            </>
          )}
        </For>
        <Show when={final()}>
          <dt>结论</dt>
          <dd>{prefetchSummary({ ...props.tool, decision_api_ms: undefined })}</dd>
        </Show>
        <Show when={final()?.reason_code === "precise_local" && prefetchReasonLabel(final())}>
          <dt>原因</dt>
          <dd>{prefetchReasonLabel(final())}</dd>
        </Show>
        <Show when={autoOff()}>
          <dt>自动降级</dt>
          <dd>{String(autoOff()!.reason ?? prefetchReasonLabel(autoOff()) ?? "净收益为负，已自动关闭决策 API")}</dd>
        </Show>
        <Show when={typeof props.tool.resolved_path === "string"}>
          <dt>路径</dt>
          <dd>{PATH_LABELS[String(props.tool.resolved_path)] ?? "其他"}</dd>
        </Show>
        <Show when={cost() && prefetchReasonLabel(cost())}>
          <dt>成本判断</dt>
          <dd>{prefetchReasonLabel(cost())}</dd>
        </Show>
        <Show when={typeof props.tool.decision_api_ms === "number" && Number(props.tool.decision_api_ms) > 0}>
          <dt>决策耗时</dt>
          <dd>{String(props.tool.decision_api_ms)} ms</dd>
        </Show>
      </dl>
    </div>
  );
}

/**
 * 单个工具 / 预取 / 子代理卡：默认折叠成一行，状态、耗时、失败在摘要可见，展开保留全部细节 /
 * One collapsed card; running, failure and timing stay visible, details on expand.
 */
export function isInteractiveTool(tool: Rec): boolean {
  return (
    tool.state === "pending" || tool.skippable === true || tool.requires_action === true || tool.needs_input === true
  );
}

export function reportToolText(tool: Rec): string {
  if (typeof tool.text === "string" && tool.text.trim()) return tool.text.trim();
  for (const field of [tool.arguments, tool.input]) {
    if (field && typeof field === "object" && !Array.isArray(field)) {
      const t = (field as Rec).text;
      if (typeof t === "string" && t.trim()) return t.trim();
    }
  }
  return "";
}

export function reportToolImages(tool: Rec): unknown[] | undefined {
  return Array.isArray(tool.images) ? tool.images : undefined;
}

/** 进度汇报行；有附图时在下方按网格显示缩略图，点击开灯箱 / Report line with an optional thumbnail grid that opens the lightbox. */
export function ReportLine(props: { text: string; images?: unknown }) {
  return (
    <div class="flow-report-wrap">
      <p class="flow-report" role="status">
        <span class="flow-report-dot" aria-hidden="true" />
        <span>{props.text || "进度汇报"}</span>
      </p>
      <ChatImageThumbs name={() => "进度汇报"} images={props.images} grid />
    </div>
  );
}

export function ToolCard(props: { tool: Rec; now: number; onSkipPrefetch?: (callId: string) => Promise<unknown> }) {
  const [skipError, setSkipError] = createSignal("");
  const openChild = useContext(ChildSessionOpener);
  const childId = () =>
    props.tool.child_session === true && typeof props.tool.child_id === "string" ? props.tool.child_id : undefined;
  // 折叠时不渲染正文 / Render the body only once opened.
  const tool = () => props.tool;
  const readContent = useContext(ToolContentReader);
  // Every event of the turn brings an equal copy; only another output is worth a read.
  const contentRef = createMemo(
    () => tool().replayContent as { sessionId: string; seq: string } | undefined,
    undefined,
    {
      equals: (a, b) => a?.sessionId === b?.sessionId && a?.seq === b?.seq,
    },
  );
  const [contentError, setContentError] = createSignal<string>();
  const [contentLoading, setContentLoading] = createSignal<string>();
  const loadContent = async (ref: { sessionId: string; seq: string }) => {
    if (!readContent) return;
    setContentError(undefined);
    setContentLoading(ref.seq);
    try {
      await readContent(ref.sessionId, ref.seq);
    } catch {
      if (contentRef()?.seq === ref.seq) setContentError(ref.seq);
    } finally {
      setContentLoading((active) => (active === ref.seq ? undefined : active));
    }
  };
  const chatName = () => [label(), firstLine(tool().command_summary)].filter(Boolean).join(" · ");
  if (tool().name === "tier") {
    const t = tool();
    const advice = t.advice as Rec | undefined;
    const suffix = String(t.reason).startsWith("api_unavailable")
      ? "API 不可用，回退基准"
      : t.reason === "downgrade_wait_cache_preserved"
        ? "等待连续降档确认，保留缓存"
        : t.reason === "upgrade_only"
          ? "只升不降，保留缓存"
          : t.adopted
            ? String(advice?.reason ?? t.reason)
            : "保守策略，保留现档";
    return (
      <p class="fold-line auto-tier">{`自动 · ${advice?.mode === "effort" ? `思考 ${String(t.selected_effort)}` : String(t.selected)}（${suffix}）`}</p>
    );
  }
  const isSubagent = () => tool().name === "subagent";
  const isPrefetch = () => tool().name === "prefetch";
  const final = () => tool().final as Rec | undefined;
  const isFailed = () => tool().state === "failed" && !final();
  const isRunning = () => !final() && String(tool().state ?? "running") === "running";
  const conclusion = () =>
    isFailed() ? (tool().error ?? tool().output) : (tool().output ?? tool().summary ?? tool().error);
  const usageText = () => (isSubagent() ? usageLabel(tool().usage) : null);
  const foldId = () => `tool:${String(tool().call_id ?? "")}`;
  createEffect(() => {
    const ref = contentRef();
    if (ref && isFoldOpen(foldId())) void loadContent(ref);
  });
  const elapsed = () =>
    isRunning() && (isPrefetch() || typeof tool().started_at_ms === "number")
      ? Math.max(Number(tool().duration_ms ?? 0), props.now - Number(tool().started_at_ms ?? props.now))
      : Number(tool().duration_ms ?? 0);
  // 子代理行：名字、最新进展、耗时。状态、汇报和起止时间只取同一次派发的列表项，续用的旧派发不借新结果 /
  // Subagent rows show name, latest progress and duration. Timing and reports only come from the list entry of this dispatch.
  const live = useContext(SubagentLive);
  const str = (value: unknown) => (typeof value === "string" && value.trim() ? value : undefined);
  const child = () => (isSubagent() ? live?.lookup(str(tool().child_id), str(tool().call_id)) : undefined);
  const dispatch = () => {
    const item = child();
    return item && item.call_id === tool().call_id ? item : undefined;
  };
  const agentName = () => str(tool().subagent_name) ?? str(child()?.name) ?? "";
  const agentLine = () => plainLine(agentLineRaw());
  const agentLineRaw = () => {
    const task = str(tool().task_summary) ?? str(child()?.task_summary);
    if (isFailed()) return firstLine(str(tool().error) ?? str(dispatch()?.error) ?? str(tool().output) ?? task);
    if (isRunning()) return firstLine(str(dispatch()?.latest_report?.text) ?? task);
    return firstLine(str(tool().summary) ?? str(dispatch()?.latest_report?.text) ?? task);
  };
  const agentTime = () => {
    if (isRunning()) {
      const start =
        dispatch()?.started_at_ms ??
        (typeof tool().started_at_ms === "number" ? Number(tool().started_at_ms) : undefined);
      return start === undefined ? "" : "已 " + formatElapsed((Math.max(live?.now() ?? 0, props.now) - start) / 1000);
    }
    const ms = typeof tool().duration_ms === "number" ? Number(tool().duration_ms) : dispatch()?.duration_ms;
    return typeof ms === "number" ? formatDuration(ms) : "";
  };
  const label = () =>
    isPrefetch() ? "预取" : isSubagent() ? "子代理" : toolDisplayName(String(tool().name ?? "工具"));
  // 行首只写动作，工具原名进悬停提示；没有任何说明时拿原名当对象 / The row leads with a verb; the raw tool name moves to the tooltip and stands in when there is nothing else to show.
  const verb = () => (isPrefetch() ? "预取" : isSubagent() ? "派发" : toolVerb(String(tool().name ?? "")));
  const detail = () => {
    if (isPrefetch()) return { state: "", label: "", rest: prefetchSummary(tool()) };
    const state = String(tool().state ?? "running");
    if (isSubagent()) return { state, label: toolStateLabel(state), rest: subagentSummary(tool()) };
    const hint = runCodeHint(tool());
    return {
      state,
      label: tool().background === true && isRunning() ? "后台运行中" : (hint ? "脚本" : "") + toolStateLabel(state),
      rest:
        [hint, isRunning() ? firstLine(tool().command_summary) : null, cleanRationale(tool().rationale)]
          .filter(Boolean)
          .join(" · ") || label(),
    };
  };
  const summaryDetail = createMemo(detail);
  const stateChip = () => (
    <Show when={summaryDetail().state}>
      <span class={"st st-" + summaryDetail().state} classList={{ "has-rest": !!summaryDetail().rest }}>
        {summaryDetail().label}
      </span>
    </Show>
  );
  const fullRationale = () =>
    String(tool().rationale ?? "")
      .trim()
      .replace(RATIONALE_PREFIX, "");
  const showTime = () =>
    typeof tool().duration_ms === "number" ||
    (isRunning() && (isPrefetch() || typeof tool().started_at_ms === "number"));
  const elapsedLabel = () =>
    elapsed() >= 60_000 && isRunning() ? `已 ${Math.floor(elapsed() / 60_000)} 分钟` : formatDuration(elapsed());
  const pass = () => isPrefetch() && final()?.action === "pass";
  // 进行中且还没有任何结果时，展开体显示骨架占位 / A running tool with no result yet shows a skeleton.
  const awaiting = () =>
    isRunning() && tool().display == null && tool().output == null && tool().error == null && !contentRef();
  /** The dot of the row; "attn" waits for the user. */
  const dotState = () => {
    const mark = timelineMark(tool());
    const over = mark === "done" || mark === "stopped";
    return over && !final() && isInteractiveTool(tool()) ? "attn" : mark;
  };
  const hasOpenBtn = () => isSubagent() && !!openChild && !!childId();
  const hasSkipBtn = () => isPrefetch() && !final() && tool().skippable === true && !!props.onSkipPrefetch;
  const hasName = () => Boolean(agentName() && isSubagent());
  const hasLatest = () => Boolean(isSubagent() && agentLine());
  return (
    <div
      class={`${isSubagent() ? "fold-wrap subagent-wrap" : "fold-wrap"}${hasOpenBtn() ? " has-sa-open" : ""}${hasSkipBtn() ? " has-fold-action" : ""}`}
    >
      <Fold
        class={`fold act tool-card${isPrefetch() ? " prefetch-card" : ""}${pass() ? " prefetch-pass" : ""}${isSubagent() ? " subagent-card" : ""}${hasName() ? " has-sa-name" : ""}${hasLatest() ? " has-sa-latest" : ""}${isFailed() ? " is-failed" : ""}${isRunning() ? " is-running" : ""}`}
        id={foldId()}
        summary={
          <>
            <span class={"act-dot is-" + dotState()} aria-hidden="true" />
            <span class="chev" aria-hidden="true" />
            <span class="k" title={label()}>
              {verb()}
            </span>{" "}
            <span class="tool-summary-copy">
              <Show when={!isSubagent()}>{stateChip()}</Show>
              <span class="s">{summaryDetail().rest}</span>
              <Show when={isSubagent()}>{stateChip()}</Show>
            </span>
            <Show when={agentName() && isSubagent()}>
              <AgentAvatar name={agentName()} size={16} />
              <span class="sa-name" title={agentName()}>
                {agentName()}
              </span>
            </Show>
            <Show when={isSubagent() && agentLine()}>
              <span class="sa-latest">{agentLine()}</span>
            </Show>
            <Show when={isSubagent() ? agentTime() : showTime()}>
              <span class="t">{isSubagent() ? agentTime() : elapsedLabel()}</span>
            </Show>
            <Show when={chatImagePreviewOn()}>
              <ChatImageThumbs name={chatName} images={tool().images} />
            </Show>
          </>
        }
      >
        <Show
          when={isPrefetch()}
          fallback={
            <div class="fold-body">
              <Show when={!isSubagent() && fullRationale() && fullRationale() !== cleanRationale(tool().rationale)}>
                <p>{fullRationale()}</p>
              </Show>
              <Show when={openChild && childId()}>
                {(id) => (
                  <button type="button" class="btn-secondary" onClick={() => openChild?.(id())}>
                    查看子会话
                  </button>
                )}
              </Show>
              <Show when={isSubagent() && (tool().trigger_reason || tool().brief)}>
                <div class="subagent-section subagent-trigger">
                  <strong>触发原因</strong>
                  <Show when={tool().trigger_reason}>
                    <p>{String(tool().trigger_reason)}</p>
                  </Show>
                  <Show when={tool().brief}>
                    <details class="nested">
                      <summary>任务输入</summary>
                      <pre>{String(tool().brief)}</pre>
                    </details>
                  </Show>
                </div>
              </Show>
              <Show when={isSubagent() && (typeof tool().duration_ms === "number" || usageText())}>
                <p class="subagent-meta">
                  <Show when={typeof tool().duration_ms === "number"}>
                    <span>{`耗时 ${String(tool().duration_ms)} ms`}</span>
                  </Show>
                  <Show when={usageText()}>
                    <span>{typeof tool().duration_ms === "number" ? ` · ${usageText()}` : usageText()}</span>
                  </Show>
                </p>
              </Show>
              <Show when={contentRef()}>
                {(ref) => (
                  <p class="muted" role="status">
                    {contentLoading() === ref().seq ? "正在加载完整工具输出…" : "完整工具输出尚未加载"}
                    <Show when={contentError() === ref().seq}>
                      <button type="button" class="btn-secondary" onClick={() => void loadContent(ref())}>
                        重试
                      </button>
                    </Show>
                  </p>
                )}
              </Show>
              <Show when={awaiting() && !isSubagent()}>
                <div class="act-skeleton" role="status" aria-label="等待工具结果">
                  <i />
                  <i />
                  <i />
                </div>
              </Show>
              <Show
                when={isSubagent()}
                fallback={
                  <Show when={!awaiting()}>
                    <pre
                      data-tool-kind={
                        typeof (tool().display as Rec | undefined)?.kind === "string"
                          ? String((tool().display as Rec).kind)
                          : undefined
                      }
                    >
                      {formatToolDisplay(tool().display, label()) ??
                        (tool().output != null
                          ? formatToolOutput(tool().output, label())
                          : String(tool().error ?? "等待工具结果"))}
                    </pre>
                  </Show>
                }
              >
                <div class="subagent-section subagent-conclusion">
                  <strong>{isFailed() ? "失败原因" : "子代理结论"}</strong>
                  {/* 结论是散文，按 Markdown 渲染；失败原因保留等宽原文 / Conclusions are prose; failure reasons stay verbatim. */}
                  <Show
                    when={!isFailed() && conclusion() != null}
                    fallback={<pre>{String(conclusion() ?? "等待子代理结论")}</pre>}
                  >
                    <div class="subagent-prose">
                      <Markdown text={String(conclusion())} />
                    </div>
                  </Show>
                </div>
              </Show>
              <Show when={!chatImagePreviewOn()}>
                <ChatImageThumbs name={chatName} images={tool().images} grid />
              </Show>
              <Show when={tool().output_truncated}>
                <p class="muted">显示摘要，完整输出保存在工具记录中</p>
              </Show>
            </div>
          }
        >
          <PrefetchBody tool={tool()} />
        </Show>
      </Fold>
      <Show when={isSubagent() && openChild && childId()}>
        {(id) => (
          <button
            type="button"
            class="sa-open"
            aria-label={"查看子代理 " + (agentName() || id())}
            onClick={() => openChild?.(id())}
          >
            查看
          </button>
        )}
      </Show>
      <Show when={isPrefetch() && !final() && tool().skippable === true && props.onSkipPrefetch}>
        <button
          type="button"
          class="btn-secondary btn-sm fold-action"
          onClick={() =>
            void props.onSkipPrefetch!(String(tool().call_id)).catch(() => setSkipError("跳过失败，请重试"))
          }
        >
          跳过调查，继续本轮
        </button>
        <Show when={skipError()}>
          <p role="alert" class="warn-text">
            {skipError()}
          </p>
        </Show>
      </Show>
    </div>
  );
}

/** A group of tool cards (legacy turns and the prefetch area). */
export function ToolActivity(props: {
  events: DurableEvent[];
  onSkipPrefetch?: (callId: string) => Promise<unknown>;
  /** Lets the caller mark a tool as interrupted when its run is over but it never finished. */
  settle?: (tool: Rec) => Rec;
}) {
  const rows = createMemo(() =>
    [...toolCalls(props.events)].map(([id, tool]) => ({ id, tool: props.settle?.(tool) ?? tool })),
  );
  const [now, setNow] = createSignal(Date.now());
  // Only unfinished tools need the clock.
  const ticking = createMemo(() => rows().some(({ tool }) => (tool.state ?? "running") === "running" && !tool.final));
  createEffect(() => {
    if (!ticking()) return;
    setNow(Date.now());
    const id = visibleClock(() => setNow(Date.now()), 250);
    onCleanup(() => id());
  });
  return (
    <section class="tool-activity" aria-label="工具调用">
      <KeyedFor each={rows()} by={(row) => row.id}>
        {(row) => (
          <Show
            when={row().tool.name === "report"}
            fallback={<ToolCard tool={row().tool} now={now()} onSkipPrefetch={props.onSkipPrefetch} />}
          >
            <ReportLine text={reportToolText(row().tool)} images={reportToolImages(row().tool)} />
          </Show>
        )}
      </KeyedFor>
    </section>
  );
}
