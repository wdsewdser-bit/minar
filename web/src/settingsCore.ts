import type {
  FeaturePreset,
  HarnessFeatures,
  ModelPoolItem,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
} from "./types.ts";

export const PRESET_FEATURES: Record<FeaturePreset, HarnessFeatures> = {
  ultra_saver: {
    enable_prefetch: true,
    enable_rationale: true,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    enable_bash_compress: true,
    tool_surface_mode: "compact_2",
  },
  balanced: {
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    enable_bash_compress: true,
    tool_surface_mode: "classic_tools",
  },
  vanilla_classic: {
    enable_prefetch: false,
    enable_rationale: false,
    enable_rewind_squash: false,
    enable_thinking_tail_strip: false,
    enable_silent_preflight: false,
    enable_skeletal_handoff: false,
    enable_inline_notes: false,
    enable_anti_slump: false,
    enable_bash_compress: false,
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

export type BooleanFeatureKey = Exclude<keyof HarnessFeatures, "tool_surface_mode">;

export interface FeatureFlagMeta {
  key: BooleanFeatureKey;
  zh: string;
  en: string;
}

export const FEATURE_FLAGS_META: FeatureFlagMeta[] = [
  { key: "enable_prefetch", zh: "前置源码切片预取", en: "Smart Slice Prefetch" },
  { key: "enable_rationale", zh: "强制 rationale 思考结晶", en: "Mandatory Rationale & Thinking Strip" },
  { key: "enable_rewind_squash", zh: "微事务检查点闪回折叠", en: "Rewind-Squash Compaction" },
  { key: "enable_thinking_tail_strip", zh: "Idle 尾部思考块剥离", en: "Idle Thinking Tail Strip" },
  { key: "enable_silent_preflight", zh: "批次双层静默预检", en: "Batch Silent Preflight" },
  { key: "enable_skeletal_handoff", zh: "15k 抽骨换窗与章节塔", en: "15k Skeletal Handoff & Tower" },
  { key: "enable_inline_notes", zh: "正文 <note> 流式顺手记", en: "Inline <note> Extraction" },
  { key: "enable_anti_slump", zh: "low 档防滑坡自动提档", en: "Anti-Slump Auto Escalation" },
  { key: "enable_bash_compress", zh: "bash exit 0 日志静默折叠", en: "Bash Exit-0 Log Compression" },
];

export const TIER_ORDER: Tier[] = ["low", "med", "high", "xhigh"];

export const TIER_LABELS: Record<Tier, { zh: string; en: string }> = {
  low: { zh: "极速轻量 (low)", en: "Lightweight (low)" },
  med: { zh: "主力腰部 (med)", en: "Workhorse (med)" },
  high: { zh: "旗舰攻坚 (high)", en: "Flagship (high)" },
  xhigh: { zh: "超旗舰极限 (xhigh)", en: "Extreme (xhigh)" },
};

export const THINKING_LEVELS: ThinkingLevel[] = ["off", "low", "medium", "high", "xhigh"];

export const DEFAULT_TIERS: TierBindingInfo[] = [
  {
    "tier": "low",
    "primary": {
      "provider_id": "deepseek",
      "model_id": "ds4.1-flash",
      "default_thinking": "off"
    },
    "fallback": null
  },
  {
    "tier": "med",
    "primary": {
      "provider_id": "claude-bridge",
      "model_id": "claude-sonnet-5-5",
      "default_thinking": "medium"
    },
    "fallback": {
      "provider_id": "agy",
      "model_id": "gemini-4-hydrogen-high",
      "default_thinking": "medium"
    }
  },
  {
    "tier": "high",
    "primary": {
      "provider_id": "claude-bridge",
      "model_id": "claude-opus-5-5",
      "default_thinking": "high"
    },
    "fallback": {
      "provider_id": "agy",
      "model_id": "gemini-4-argon-medium",
      "default_thinking": "high"
    }
  },
  {
    "tier": "xhigh",
    "primary": {
      "provider_id": "claude-bridge",
      "model_id": "claude-opus-5-5",
      "default_thinking": "xhigh"
    },
    "fallback": null
  }
];

export const DEFAULT_MODEL_POOL: ModelPoolItem[] = [
  {
    "provider_id": "deepseek",
    "model_id": "ds4.1-flash",
    "alias": "deepseek/ds4.1-flash",
    "default_thinking": "off",
    "context_window": 128000,
    "supports_vision": false,
    "max_output_tokens": 16384
  },
  {
    "provider_id": "claude-bridge",
    "model_id": "claude-sonnet-5-5",
    "alias": "claude-bridge/claude-sonnet-5-5",
    "default_thinking": "medium",
    "context_window": 200000,
    "supports_vision": true,
    "max_output_tokens": 16384
  },
  {
    "provider_id": "claude-bridge",
    "model_id": "claude-opus-5-5",
    "alias": "claude-bridge/claude-opus-5-5",
    "default_thinking": "high",
    "context_window": 200000,
    "supports_vision": true,
    "max_output_tokens": 16384
  },
  {
    "provider_id": "agy",
    "model_id": "gemini-4-hydrogen-high",
    "alias": "agy/gemini-4-hydrogen-high",
    "default_thinking": "high",
    "context_window": 512000,
    "supports_vision": false,
    "max_output_tokens": 16384
  },
  {
    "provider_id": "agy",
    "model_id": "gemini-4-hydrogen-medium",
    "alias": "agy/gemini-4-hydrogen-medium",
    "default_thinking": "medium",
    "context_window": 256000,
    "supports_vision": false,
    "max_output_tokens": 16384
  },
  {
    "provider_id": "agy",
    "model_id": "gemini-4-argon-medium",
    "alias": "agy/gemini-4-argon-medium",
    "default_thinking": "high",
    "context_window": 512000,
    "supports_vision": false,
    "max_output_tokens": 16384
  }
];

export function applyPreset(preset: FeaturePreset): HarnessFeatures {
  return { ...PRESET_FEATURES[preset] };
}

export function detectPreset(features: HarnessFeatures): FeaturePreset | null {
  for (const preset of ["ultra_saver", "balanced", "vanilla_classic"] as FeaturePreset[]) {
    const ref = PRESET_FEATURES[preset];
    const allMatch = (Object.keys(ref) as (keyof HarnessFeatures)[]).every(
      (k) => features[k] === ref[k],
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
