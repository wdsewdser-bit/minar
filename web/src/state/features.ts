import type { RpcArgs } from "../rpc/methods.ts";
import type {
  FeaturePreset,
  HarnessFeatures,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
  UltraDefaultTiers,
  UltraRole,
} from "../types.ts";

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
    enable_tier2_preflight: false,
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
    image_ttl_turns: 3,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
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
    enable_tier2_preflight: false,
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
    image_ttl_turns: 3,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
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
    enable_tier2_preflight: false,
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
    image_ttl_turns: 3,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
    tool_surface_mode: "classic_tools",
  },
};

export function setUltraRoleTier(tiers: UltraDefaultTiers, role: UltraRole, tier: Tier): UltraDefaultTiers {
  return { ...tiers, [role]: tier };
}

export function normalizeFeatures(raw: Partial<HarnessFeatures>): HarnessFeatures {
  const imageTtl =
    typeof raw.image_ttl_turns === "number" && Number.isFinite(raw.image_ttl_turns) && raw.image_ttl_turns >= 0
      ? Math.floor(raw.image_ttl_turns)
      : 3;
  const softRemind =
    typeof raw.handoff_soft_remind_percent === "number" && Number.isFinite(raw.handoff_soft_remind_percent)
      ? Math.floor(raw.handoff_soft_remind_percent)
      : null;
  const forcePercent =
    typeof raw.handoff_force_percent === "number" && Number.isFinite(raw.handoff_force_percent)
      ? Math.floor(raw.handoff_force_percent)
      : null;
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
    enable_tier2_preflight: raw.enable_tier2_preflight ?? false,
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
    image_ttl_turns: imageTtl,
    handoff_soft_remind_percent: softRemind,
    handoff_force_percent: forcePercent,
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
    const allMatch = (Object.keys(ref) as (keyof HarnessFeatures)[]).every((k) => norm[k] === ref[k]);
    if (allMatch) return preset;
  }
  return null;
}

/**
 * 实际生效的换窗阈值，规则同服务端 HarnessFeatures::apply_handoff_thresholds：留空时 Claude 通道 75/90，
 * 其他通道 65/75；只填一个而和另一个冲突时，让开的是没填的那个。
 * Thresholds in effect, by the server's own rule: defaults differ per channel, and when only one
 * value is set the unset one moves out of the way.
 */
export function effectiveHandoffPercent(softRemind: number | null, forcePercent: number | null, claude: boolean) {
  const urge = softRemind ?? (claude ? 75 : 65),
    force = forcePercent ?? (claude ? 90 : 75);
  if (urge < force) return { urge, force };
  return forcePercent === null ? { urge, force: Math.min(urge + 10, 99) } : { urge: Math.max(force - 10, 10), force };
}

export function validateHandoffThresholds(softRemind: number | null, forcePercent: number | null): string | null {
  if (softRemind !== null && (!Number.isInteger(softRemind) || softRemind < 10 || softRemind > 95)) {
    return "软提醒阈值需为 10–95 的整数百分比（留空使用自动默认）";
  }
  if (forcePercent !== null && (!Number.isInteger(forcePercent) || forcePercent < 15 || forcePercent > 99)) {
    return "自动换窗阈值需为 15–99 的整数百分比（留空使用自动默认）";
  }
  // 只填一个时服务端会自动让开另一个，两个都填且颠倒才算错 / Only an explicit inverted pair is an error.
  if (softRemind !== null && forcePercent !== null && softRemind >= forcePercent) {
    return `软提醒阈值（${softRemind}%）必须小于自动换窗阈值（${forcePercent}%）`;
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
): RpcArgs<"tier.set">[0] {
  const out: RpcArgs<"tier.set">[0] = {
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
