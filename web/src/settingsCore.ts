import type {
  FeaturePreset,
  HarnessFeatures,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
  UltraDefaultTiers,
  UltraRole,
} from "./types.ts";

export const PRESET_FEATURES: Record<FeaturePreset, HarnessFeatures> = {
  ultra_saver: {
    enable_browser: true,
    enable_chat_image_preview: true,
    enable_turn_quota: true,
    enable_subagents: true,
    enable_mistake_notes: false,
    enable_prefetch: false,
    enable_rationale: true,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
  enable_claude_in_turn_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    anti_slump_mode: "subagent",
    enable_bash_compress: true,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    receipt_facts: false,
    soft_gate: true,
    agy_resident: true,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    edit_by_string: false,
    tool_surface_mode: "compact_2",
  },
  balanced: {
    enable_browser: true,
    enable_chat_image_preview: true,
    enable_turn_quota: true,
    enable_subagents: true,
    enable_mistake_notes: false,
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
  enable_claude_in_turn_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    anti_slump_mode: "subagent",
    enable_bash_compress: true,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    receipt_facts: false,
    soft_gate: false,
    agy_resident: true,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    edit_by_string: false,
    tool_surface_mode: "classic_tools",
  },
  vanilla_classic: {
    enable_browser: true,
    enable_chat_image_preview: true,
    enable_turn_quota: true,
    enable_subagents: true,
    enable_mistake_notes: false,
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: false,
    enable_thinking_tail_strip: false,
    enable_silent_preflight: false,
    enable_skeletal_handoff: false,
  enable_claude_in_turn_handoff: true,
    enable_inline_notes: false,
    enable_anti_slump: false,
    anti_slump_mode: "subagent",
    enable_bash_compress: false,
    targeted_verify: false,
    trace_bundling: false,
    proof_carrying_patch: false,
    receipt_facts: false,
    soft_gate: false,
    agy_resident: false,
    agy_gateway: false,
    compact_edit_ack: false,
    object_object_hint: false,
    edit_by_string: false,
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
    zh: "节省上下文",
    en: "Context Saver",
    descZh: "以 run_code 为主要工具入口，压缩上下文，不预取代码。",
    descEn: "Use a compact tool set and compress context without prefetching code.",
  },
  {
    id: "balanced",
    zh: "均衡模式",
    en: "Balanced",
    descZh: "用读、写、改、执行命令等独立工具，保留历史压缩，不预取代码。",
    descEn: "Use separate tools and keep history compaction without prefetching code.",
  },
  {
    id: "vanilla_classic",
    zh: "原生经典模式",
    en: "Vanilla Classic",
    descZh: "用读、写、改、执行命令等独立工具；关闭历史压缩，保留浏览器、截图预览和订阅额度记录。",
    descEn: "Use separate tools without history compaction; keep the browser, screenshot previews, and quota tracking.",
  },
];

export type BooleanFeatureKey = Exclude<keyof HarnessFeatures, "tool_surface_mode" | "anti_slump_mode">;

export type FeatureFlagGroup = "core" | "experimental";

export interface FeatureFlagMeta {
  descZh?: string;
  descEn?: string;
  key: BooleanFeatureKey;
  zh: string;
  en: string;
  group: FeatureFlagGroup;
}

export const FEATURE_FLAGS_META: FeatureFlagMeta[] = [
  { key: "enable_browser", zh: "内置浏览器工具", en: "Browser Tool", group: "core" },
  { key: "enable_chat_image_preview", zh: "聊天内图片预览", en: "Chat Image Preview", group: "core" },
  { key: "enable_turn_quota", zh: "按回合记录订阅额度", en: "Per-turn Subscription Quota", group: "core" },
  { key: "enable_subagents", zh: "允许子代理", en: "Enable Subagents", group: "core" },
  { key: "enable_prefetch", zh: "回答前先找相关代码", en: "Smart Slice Prefetch", group: "core" },
  { key: "enable_rationale", zh: "回合结束后清掉旧的思考内容", en: "Strip Outdated Thinking", descZh: "在后端支持时，不再把已结束的旧思考带入后续回合；工具调用理由始终选填。", descEn: "Omit sealed historical thinking from later turns on supported backends. Tool rationales are always optional.", group: "core" },
  { key: "enable_rewind_squash", zh: "回退时折叠中间步骤", en: "Rewind-Squash Compaction", group: "core" },
  { key: "enable_thinking_tail_strip", zh: "Idle 尾部思考块剥离", en: "Idle Thinking Tail Strip", group: "core" },
  { key: "enable_silent_preflight", zh: "批次双层静默预检", en: "Batch Silent Preflight", group: "core" },
  { key: "enable_skeletal_handoff", zh: "长对话历史压缩", en: "Long Conversation History Compaction", group: "core" },
  { key: "enable_claude_in_turn_handoff", zh: "Claude 回合内换窗", en: "Claude In-turn Handoff", group: "core" },
  { key: "enable_inline_notes", zh: "正文 <note> 流式顺手记", en: "Inline <note> Extraction", group: "core" },
  { key: "enable_anti_slump", zh: "low 档防滑坡保护", en: "Anti-Slump Guard", group: "core" },
  { key: "enable_bash_compress", zh: "bash exit 0 日志静默折叠", en: "Bash Exit-0 Log Compression", group: "core" },
  { key: "soft_gate", zh: "动态软闸门", en: "Dynamic Soft Gate", group: "core" },
  { key: "targeted_verify", zh: "写后受控定向验证", en: "Targeted Post-Write Verify", group: "experimental" },
  { key: "trace_bundling", zh: "失败堆栈源码上下文抽取", en: "Failure Trace Context Bundling", group: "experimental" },
  { key: "proof_carrying_patch", zh: "补丁与验证证据版本绑定", en: "Proof-Carrying Patch", group: "experimental" },
  { key: "receipt_facts", zh: "事实验证回执投影", en: "Fact-Backed Receipt Projection", group: "experimental" },
  { key: "compact_edit_ack", zh: "精简文件写入回执", en: "Compact File Write Receipts", group: "experimental" },
  { key: "object_object_hint", zh: "对象转字符串提示", en: "Object Stringification Hint", group: "experimental" },
  { key: "edit_by_string", zh: "字符串编辑", en: "Edit by String", group: "experimental" },
  { key: "agy_resident", zh: "AGY 后台常驻交互模式", en: "AGY Resident Interactive Mode", group: "experimental" },
  { key: "enable_mistake_notes", zh: "自动记错", en: "Auto Mistake Notes", descZh: "Claude SDK 执行模型验证修正后自行写笔记，只在同一次运行换窗时保留。需要开启 Claude 回合内换窗和长对话历史压缩。可以和子代理同时开启，但不会直接记入子代理的报告。新会话继承此设置，单个会话可以覆盖；保存后下次运行生效。", group: "experimental" },
  { key: "agy_gateway", zh: "AGY 本地 Gemini 原生网关", en: "AGY Local Gemini Native Gateway", group: "experimental" },
];

export const TIER_ORDER: Tier[] = ["low", "med", "high", "xhigh"];

export const ULTRA_ROLES: ReadonlyArray<[UltraRole, string]> = [
  ["main", "主会话"], ["lead", "组长"], ["one_shot", "一次性成员"], ["resident", "驻留成员"], ["review", "审查"],
];

export function setUltraRoleTier(tiers: UltraDefaultTiers, role: UltraRole, tier: Tier): UltraDefaultTiers {
  return { ...tiers, [role]: tier };
}

export const TIER_LABELS: Record<Tier, { zh: string; en: string }> = {
  low: { zh: "轻量 (low)", en: "Lightweight (low)" },
  med: { zh: "主力 (med)", en: "Workhorse (med)" },
  high: { zh: "旗舰 (high)", en: "Flagship (high)" },
  xhigh: { zh: "极限 (xhigh)", en: "Extreme (xhigh)" },
};

export const THINKING_LEVELS: ThinkingLevel[] = ["off", "low", "medium", "high", "xhigh", "max"];

export function normalizeFeatures(raw: Partial<HarnessFeatures>): HarnessFeatures {
  return {
    enable_browser: raw.enable_browser ?? true,
    enable_chat_image_preview: raw.enable_chat_image_preview ?? true,
    enable_turn_quota: raw.enable_turn_quota ?? true,
    enable_subagents: raw.enable_subagents ?? true,
    enable_mistake_notes: raw.enable_mistake_notes ?? false,
    enable_prefetch: raw.enable_prefetch ?? false,
    enable_rationale: raw.enable_rationale ?? false,
    enable_rewind_squash: raw.enable_rewind_squash ?? false,
    enable_thinking_tail_strip: raw.enable_thinking_tail_strip ?? false,
    enable_silent_preflight: raw.enable_silent_preflight ?? false,
    enable_skeletal_handoff: raw.enable_skeletal_handoff ?? false,
    enable_claude_in_turn_handoff: raw.enable_claude_in_turn_handoff ?? true,
    enable_inline_notes: raw.enable_inline_notes ?? false,
    enable_anti_slump: raw.enable_anti_slump ?? false,
    anti_slump_mode: raw.anti_slump_mode ?? "subagent",
    enable_bash_compress: raw.enable_bash_compress ?? false,
    targeted_verify: raw.targeted_verify ?? false,
    trace_bundling: raw.trace_bundling ?? false,
    proof_carrying_patch: raw.proof_carrying_patch ?? false,
    receipt_facts: raw.receipt_facts ?? false,
    soft_gate: raw.soft_gate ?? true,
    agy_resident: raw.agy_resident ?? true,
    agy_gateway: raw.agy_gateway ?? false,
    compact_edit_ack: raw.compact_edit_ack ?? false,
    object_object_hint: raw.object_object_hint ?? false,
    edit_by_string: raw.edit_by_string ?? false,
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
  if (scope === "project") {
    if (!id) throw new Error("无法保存到当前项目：没有工作区 ID，请先打开一个项目会话。");
    out.id = id;
  }
  if (binding.fallback) out.fallback = binding.fallback;
  return out;
}
