import type { ToolData } from "./toolCalls.ts";
import { toolStateLabel } from "./toolText.ts";

/**
 * Labels of the known reason codes of a prefetch. An unknown code counts as skipped; the raw code is never
 * shown.
 */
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

/** The label of the server or of a known code. Raw reasons and unknown codes are shown as skipped. */
export function prefetchReasonLabel(data: Record<string, unknown> | undefined): string | null {
  if (!data) return null;
  if (typeof data.reason_label === "string" && data.reason_label.trim() && /[一-鿿]/.test(data.reason_label))
    return data.reason_label;
  const code =
    typeof data.reason_code === "string" ? data.reason_code : typeof data.reason === "string" ? data.reason : "";
  if (!code) return null;
  return PREFETCH_REASON_LABELS[code] ?? "已跳过";
}

export const PATH_LABELS: Record<string, string> = {
  local: "本地定位",
  subagent: "只读调查",
  pass: "未注入",
  skipped: "已跳过",
  fallback: "回退主对话",
};

const COST_SKIP_CODES = new Set(["main_not_dearer", "non_positive_net", "unknown_price"]);

const stagesFor = (tool: ToolData) =>
  ((tool.final as ToolData | undefined)?.stages ?? tool.stages) as ToolData | undefined;

const phaseMap = (tool: ToolData) => (tool.phases as Record<string, ToolData> | undefined) ?? {};

// Old events put a cost skip on the local phase. Treat it as an agent skip on replay.
function legacyCostSkip(tool: ToolData): ToolData | undefined {
  const local = phaseMap(tool).local;
  return local?.state === "skipped" && COST_SKIP_CODES.has(String(local.reason_code ?? local.reason))
    ? local
    : undefined;
}

const hitLabel = (count: number) => (count === 0 ? "未命中" : `命中 ${count} 段`);

export function prefetchStages(tool: ToolData): { label: string; text: string }[] {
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

/** The turn went on without a look into the code. */
function prefetchNotNeeded(tool: ToolData): boolean {
  const final = tool.final as ToolData | undefined;
  return (
    final?.action === "pass" &&
    !final.timeout &&
    typeof stagesFor(tool)?.exact_slices !== "number" &&
    !legacyCostSkip(tool) &&
    final.reason_code !== "no_evidence"
  );
}

/** Nothing was looked up or weighed and no model was asked, so there is nothing to tell. */
export const prefetchDidNothing = (tool: ToolData) =>
  tool.name === "prefetch" &&
  prefetchNotNeeded(tool) &&
  !(Number(tool.decision_api_ms) > 0) &&
  !tool.cost &&
  !tool.auto_off;

/** Authoritative outcome wins; phases only while running. */
export function prefetchSummary(tool: ToolData): string {
  const final = tool.final as ToolData | undefined;
  const ms =
    typeof tool.decision_api_ms === "number" && tool.decision_api_ms > 0 ? ` · 决策 ${tool.decision_api_ms}ms` : "";
  if (final) {
    const slices = Array.isArray(final.slices) ? final.slices.length : 0;
    if (final.timeout) return "超时，继续主对话" + ms;
    if (final.action === "prefetch") return (slices ? `已注入 ${slices} 段代码` : "证据已就绪") + ms;
    if (final.action === "pass") return (prefetchNotNeeded(tool) ? "不需要" : "未注入预取证据") + ms;
    return (prefetchReasonLabel(final) ?? "已跳过") + ms;
  }
  const stage = prefetchStages(tool).at(-1);
  return stage
    ? `${tool.phase === "agent" && tool.state === "running" ? "子代理调查" : stage.label} · ${stage.text}`
    : `精确定位 · ${toolStateLabel(tool.state)}`;
}
