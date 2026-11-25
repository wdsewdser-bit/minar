import type {
  FeaturePreset,
  HarnessFeatures,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
} from "./types.ts";

export const PRESET_FEATURES: Record<FeaturePreset, HarnessFeatures> = {
  ultra_saver: {
    enable_browser: true,
    enable_prefetch: true,
    enable_rationale: true,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    anti_slump_mode: "subagent",
    enable_bash_compress: true,
    pytest_summary: false,
  compact_grep_view: false,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    failed_bash_fold: false,
    receipt_facts: false,
    delta_read: false,
    soft_gate: true,
    run_code_desc_v2: false,
    agy_resident: true,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    tool_surface_mode: "compact_2",
  },
  balanced: {
    enable_browser: true,
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    anti_slump_mode: "subagent",
    enable_bash_compress: true,
    pytest_summary: false,
  compact_grep_view: false,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    failed_bash_fold: false,
    receipt_facts: false,
    delta_read: false,
    soft_gate: false,
    run_code_desc_v2: false,
    agy_resident: true,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    tool_surface_mode: "classic_tools",
  },
  vanilla_classic: {
    enable_browser: true,
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: false,
    enable_thinking_tail_strip: false,
    enable_silent_preflight: false,
    enable_skeletal_handoff: false,
    enable_inline_notes: false,
    enable_anti_slump: false,
    anti_slump_mode: "subagent",
    enable_bash_compress: false,
    pytest_summary: false,
  compact_grep_view: false,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    failed_bash_fold: false,
    receipt_facts: false,
    delta_read: false,
    soft_gate: false,
    run_code_desc_v2: false,
    agy_resident: false,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    tool_surface_mode: "classic_tools",
  },
};

export interface PresetMeta {
  id: FeaturePreset;
  zh: string;
  en: string;
  descZh: string;
  descEn: string;
}

export const PRESET_META: PresetMeta[] = [
  {
    id: "ultra_saver",
    zh: "极限省额模式",
    en: "Ultra Saver",
    descZh: "全部优化开启 + compact_2 双工具面",
    descEn: "All optimizations ON + compact_2 tool surface",
  },
  {
    id: "balanced",
    zh: "均衡模式",
    en: "Balanced",
    descZh: "保留后台压缩与护栏，关闭预取/rationale + classic_tools",
    descEn: "Background compaction & guards ON, prefetch/rationale OFF + classic_tools",
  },
  {
    id: "vanilla_classic",
    zh: "原生经典模式",
    en: "Vanilla Classic",
    descZh: "全部优化关闭 + classic_tools 传统 8 工具",
    descEn: "All optimizations OFF + classic_tools surface",
  },
];

export type BooleanFeatureKey = Exclude<keyof HarnessFeatures, "tool_surface_mode" | "anti_slump_mode">;

export type FeatureFlagGroup = "core" | "experimental";

export interface FeatureFlagMeta {
  key: BooleanFeatureKey;
  zh: string;
  en: string;
  group: FeatureFlagGroup;
}

export const FEATURE_FLAGS_META: FeatureFlagMeta[] = [
  { key: "enable_browser", zh: "内置浏览器工具", en: "Browser Tool", group: "core" },
  { key: "enable_prefetch", zh: "前置源码切片预取", en: "Smart Slice Prefetch", group: "core" },
  { key: "enable_rationale", zh: "强制 rationale 思考结晶", en: "Mandatory Rationale & Thinking Strip", group: "core" },
  { key: "enable_rewind_squash", zh: "微事务检查点闪回折叠", en: "Rewind-Squash Compaction", group: "core" },
  { key: "enable_thinking_tail_strip", zh: "Idle 尾部思考块剥离", en: "Idle Thinking Tail Strip", group: "core" },
  { key: "enable_silent_preflight", zh: "批次双层静默预检", en: "Batch Silent Preflight", group: "core" },
  { key: "enable_skeletal_handoff", zh: "15k 抽骨换窗与章节塔", en: "15k Skeletal Handoff & Tower", group: "core" },
  { key: "enable_inline_notes", zh: "正文 <note> 流式顺手记", en: "Inline <note> Extraction", group: "core" },
  { key: "enable_anti_slump", zh: "low 档防滑坡保护", en: "Anti-Slump Guard", group: "core" },
  { key: "enable_bash_compress", zh: "bash exit 0 日志静默折叠", en: "Bash Exit-0 Log Compression", group: "core" },
  { key: "soft_gate", zh: "动态软闸门", en: "Dynamic Soft Gate", group: "core" },
  { key: "pytest_summary", zh: "pytest/编译日志结构化摘要", en: "Pytest & Build Summary", group: "experimental" },
  { key: "compact_grep_view", zh: "grep 结果紧凑显示", en: "Compact Grep View", group: "experimental" },
  { key: "targeted_verify", zh: "写后受控定向验证", en: "Targeted Post-Write Verify", group: "experimental" },
  { key: "trace_bundling", zh: "失败堆栈源码上下文抽取", en: "Failure Trace Context Bundling", group: "experimental" },
  { key: "proof_carrying_patch", zh: "补丁与验证证据版本绑定", en: "Proof-Carrying Patch", group: "experimental" },
  { key: "failed_bash_fold", zh: "失败 Bash 原始输出折叠", en: "Failed Bash Output Fold", group: "experimental" },
  { key: "receipt_facts", zh: "事实验证回执投影", en: "Fact-Backed Receipt Projection", group: "experimental" },
  { key: "delta_read", zh: "状态化增量读取去重", en: "Stateful Delta-Read Deduplication", group: "experimental" },
  { key: "run_code_desc_v2", zh: "run_code v2 行为范式说明", en: "run_code v2 Description", group: "experimental" },
  { key: "compact_edit_ack", zh: "精简文件写入回执", en: "Compact File Write Receipts", group: "experimental" },
  { key: "object_object_hint", zh: "对象转字符串提示", en: "Object Stringification Hint", group: "experimental" },
  { key: "agy_resident", zh: "AGY 后台常驻交互模式", en: "AGY Resident Interactive Mode", group: "experimental" },
  { key: "agy_gateway", zh: "AGY 本地 Gemini 原生网关", en: "AGY Local Gemini Native Gateway", group: "experimental" },
];

export const TIER_ORDER: Tier[] = ["low", "med", "high", "xhigh"];

export const TIER_LABELS: Record<Tier, { zh: string; en: string }> = {
  low: { zh: "极速轻量 (low)", en: "Lightweight (low)" },
  med: { zh: "主力腰部 (med)", en: "Workhorse (med)" },
  high: { zh: "旗舰攻坚 (high)", en: "Flagship (high)" },
  xhigh: { zh: "超旗舰极限 (xhigh)", en: "Extreme (xhigh)" },
};

export const THINKING_LEVELS: ThinkingLevel[] = ["off", "low", "medium", "high", "xhigh"];

export function normalizeFeatures(raw: Partial<HarnessFeatures>): HarnessFeatures {
  return {
    enable_browser: raw.enable_browser ?? true,
    enable_prefetch: raw.enable_prefetch ?? false,
    enable_rationale: raw.enable_rationale ?? false,
    enable_rewind_squash: raw.enable_rewind_squash ?? false,
    enable_thinking_tail_strip: raw.enable_thinking_tail_strip ?? false,
    enable_silent_preflight: raw.enable_silent_preflight ?? false,
    enable_skeletal_handoff: raw.enable_skeletal_handoff ?? false,
    enable_inline_notes: raw.enable_inline_notes ?? false,
    enable_anti_slump: raw.enable_anti_slump ?? false,
    anti_slump_mode: raw.anti_slump_mode ?? "subagent",
    enable_bash_compress: raw.enable_bash_compress ?? false,
    pytest_summary: raw.pytest_summary ?? false,
    compact_grep_view: raw.compact_grep_view ?? false,
    targeted_verify: raw.targeted_verify ?? false,
    trace_bundling: raw.trace_bundling ?? false,
    proof_carrying_patch: raw.proof_carrying_patch ?? false,
    failed_bash_fold: raw.failed_bash_fold ?? false,
    receipt_facts: raw.receipt_facts ?? false,
    delta_read: raw.delta_read ?? false,
    soft_gate: raw.soft_gate ?? true,
    run_code_desc_v2: raw.run_code_desc_v2 ?? false,
    agy_resident: raw.agy_resident ?? true,
    agy_gateway: raw.agy_gateway ?? false,
    compact_edit_ack: raw.compact_edit_ack ?? false,
    object_object_hint: raw.object_object_hint ?? false,
    tool_surface_mode: raw.tool_surface_mode ?? "compact_2",
  };
}

export function applyPreset(preset: FeaturePreset): HarnessFeatures {
  return { ...PRESET_FEATURES[preset] };
}

export function detectPreset(features: HarnessFeatures): FeaturePreset | null {
  const norm = normalizeFeatures(features);
  for (const preset of ["ultra_saver", "balanced", "vanilla_classic"] as FeaturePreset[]) {
    const ref = PRESET_FEATURES[preset];
    const allMatch = (Object.keys(ref) as (keyof HarnessFeatures)[]).every(
      (k) => norm[k] === ref[k],
    );
    if (allMatch) return preset;
  }
  return null;
}

export function updateTierBinding(
  tiers: TierBindingInfo[],
  tier: Tier,
  role: "primary" | "fallback",
  target: TierBindingTarget | null,
): TierBindingInfo[] {
  return tiers.map((item) => {
    if (item.tier !== tier) return item;
    if (role === "primary") {
      if (!target) return item;
      return { ...item, primary: { ...target } };
    }
    return { ...item, fallback: target ? { ...target } : null };
  });
}

export function buildTierSetParams(
  scope: "machine" | "project",
  binding: TierBindingInfo,
  id?: string,
): Record<string, unknown> {
  const out: Record<string, unknown> = {
    scope,
    tier: binding.tier,
    primary: binding.primary,
  };
  if (id) out.id = id;
  if (binding.fallback) out.fallback = binding.fallback;
  return out;
}
