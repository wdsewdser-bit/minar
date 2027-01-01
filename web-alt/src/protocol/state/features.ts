import { t } from "../i18n/translate.ts";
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

/** The models that read text in pictures reliably. */
const PICTURE_MODELS = ["claude-opus-5-6", "claude-sonnet-5-6"];

export const PRESET_FEATURES: Record<FeaturePreset, HarnessFeatures> = {
  ultra_saver: {
    enable_browser: true,
    enable_web_search: true,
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
    enable_in_turn_handoff: true,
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
    numbered_experience: false,
    text_pictures: false,
    text_picture_models: PICTURE_MODELS,
    text_picture_styles: {},
    program_pictures: false,
    handoff_pictures: false,
    image_ttl_turns: 3,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
    tool_surface_mode: "compact_2",
  },
  balanced: {
    enable_browser: true,
    enable_web_search: true,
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
    enable_in_turn_handoff: true,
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
    numbered_experience: false,
    text_pictures: false,
    text_picture_models: PICTURE_MODELS,
    text_picture_styles: {},
    program_pictures: false,
    handoff_pictures: false,
    image_ttl_turns: 3,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
    tool_surface_mode: "classic_tools",
  },
  vanilla_classic: {
    enable_browser: true,
    enable_web_search: true,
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
    enable_in_turn_handoff: true,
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
    numbered_experience: false,
    text_pictures: false,
    text_picture_models: PICTURE_MODELS,
    text_picture_styles: {},
    program_pictures: false,
    handoff_pictures: false,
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
    enable_web_search: raw.enable_web_search ?? true,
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
    enable_in_turn_handoff: raw.enable_in_turn_handoff ?? true,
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
    numbered_experience: raw.numbered_experience ?? false,
    text_pictures: raw.text_pictures ?? false,
    text_picture_models: raw.text_picture_models ?? PICTURE_MODELS,
    text_picture_styles: raw.text_picture_styles ?? {},
    program_pictures: raw.program_pictures ?? false,
    handoff_pictures: raw.handoff_pictures ?? false,
    image_ttl_turns: imageTtl,
    handoff_soft_remind_percent: softRemind,
    handoff_force_percent: forcePercent,
    tool_surface_mode: raw.tool_surface_mode ?? "compact_2",
  };
}

/** Whether a feature has the same value in both. The server keeps the names of a list or of a table in order. */
export const sameFeature = (a: HarnessFeatures, b: HarnessFeatures, key: keyof HarnessFeatures): boolean =>
  JSON.stringify(a[key]) === JSON.stringify(b[key]);

export function applyPreset(preset: FeaturePreset): HarnessFeatures {
  return { ...PRESET_FEATURES[preset] };
}

export function detectPreset(features: HarnessFeatures): FeaturePreset | null {
  const norm = normalizeFeatures(features);
  for (const preset of ["ultra_saver", "balanced", "vanilla_classic"] as FeaturePreset[]) {
    const ref = PRESET_FEATURES[preset];
    const allMatch = (Object.keys(ref) as (keyof HarnessFeatures)[]).every((k) => sameFeature(norm, ref, k));
    if (allMatch) return preset;
  }
  return null;
}

/**
 * Thresholds in effect, by the server's own rule: defaults differ per channel, and when only one value is set
 * the unset one moves out of the way.
 */
export function effectiveHandoffPercent(softRemind: number | null, forcePercent: number | null, claude: boolean) {
  const urge = softRemind ?? (claude ? 75 : 65),
    force = forcePercent ?? (claude ? 90 : 75);
  if (urge < force) return { urge, force };
  return forcePercent === null ? { urge, force: Math.min(urge + 10, 99) } : { urge: Math.max(force - 10, 10), force };
}

export function validateHandoffThresholds(softRemind: number | null, forcePercent: number | null): string | null {
  if (softRemind !== null && (!Number.isInteger(softRemind) || softRemind < 10 || softRemind > 95)) {
    return t("The reminder must be a whole percentage from 10 to 95 (empty: chosen automatically)");
  }
  if (forcePercent !== null && (!Number.isInteger(forcePercent) || forcePercent < 15 || forcePercent > 99)) {
    return t("The automatic new window must be a whole percentage from 15 to 99 (empty: chosen automatically)");
  }
  // Only an explicit inverted pair is an error.
  if (softRemind !== null && forcePercent !== null && softRemind >= forcePercent) {
    return t("The reminder ({remind}%) must come before the automatic new window ({force}%)", {
      remind: softRemind,
      force: forcePercent,
    });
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
    if (!id)
      throw new Error(
        t(
          "This cannot be saved for the project: its working directory is not known. Open a session of the project first.",
        ),
      );
    out.id = id;
  }
  if (binding.fallback) out.fallback = binding.fallback;
  return out;
}
