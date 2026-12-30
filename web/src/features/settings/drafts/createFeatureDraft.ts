import { createMemo, createSignal } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import { applyPreset, detectPreset, normalizeFeatures, validateHandoffThresholds } from "../../../state/features.ts";
import { isMethodUnsupported } from "../../../state/selectors.ts";
import type { FeaturePreset, HarnessFeatures } from "../../../types.ts";
import { FEATURE_FLAGS_META, PRESET_META } from "../featureMeta.ts";
import { type FeatureSaveRequest, featureSaveRequest } from "../settingsSave.ts";

export interface FeatureSource {
  features: HarnessFeatures;
  activePreset: FeaturePreset | null;
  onSaveFeatures: (request: FeatureSaveRequest, next: HarnessFeatures) => Promise<void>;
  advertisedMethods?: string[];
  unsupportedMethods: Record<string, boolean>;
}

/** The features that are no switch. */
const VALUE_LABELS: ReadonlyArray<readonly [key: keyof HarnessFeatures, label: string]> = [
  ["anti_slump_mode", t("How the low tier gets help")],
  ["tool_surface_mode", t("Tool surface")],
  ["text_picture_models", t("Models that get pictures")],
  ["text_picture_styles", t("Style of the pictures")],
  ["image_ttl_turns", t("Turns whose images are kept")],
  ["handoff_soft_remind_percent", t("Reminder before a new window")],
  ["handoff_force_percent", t("Automatic new window")],
];

/** The features of this machine, chosen one by one or all at once with a preset. */
export function createFeatureDraft(props: FeatureSource) {
  const [draft, setDraft] = createSignal<{ features: HarnessFeatures; preset: FeaturePreset | null }>();
  const current = () => draft()?.features ?? normalizeFeatures(props.features);
  const request = createMemo(() => {
    const now = draft();
    return now ? featureSaveRequest(normalizeFeatures(props.features), now.features, now.preset) : null;
  });
  const dirtyLabels = createMemo(() => {
    const change = request();
    if (!change) return [];
    if (change.kind === "preset")
      return [t("Preset: {name}", { name: PRESET_META.find((p) => p.id === change.preset)!.name })];
    return [
      ...FEATURE_FLAGS_META.filter((flag) => flag.key in change.patch).map((flag) => flag.name),
      ...VALUE_LABELS.filter(([key]) => key in change.patch).map(([, label]) => label),
    ];
  });
  const saveItems = () => {
    const [submitted, change] = [draft(), request()];
    if (!submitted || !change) return [];
    const next = submitted.features;
    const run = async () => {
      const problem = validateHandoffThresholds(next.handoff_soft_remind_percent, next.handoff_force_percent);
      if (problem) throw new Error(problem);
      await props.onSaveFeatures(change, next);
      setDraft((current) => (current === submitted ? undefined : current));
    };
    return [{ key: "features", label: dirtyLabels().join(t(", ")), run }];
  };
  const active = () => props.activePreset ?? detectPreset(props.features);
  return {
    current,
    unsupported: () => isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "features.set"),
    edit: (patch: Partial<HarnessFeatures>) => setDraft({ features: { ...current(), ...patch }, preset: null }),
    choosePreset: (preset: FeaturePreset) => setDraft({ features: applyPreset(preset), preset }),
    /** The preset that the features on the page amount to, saved or not. */
    preset: () => {
      const now = draft();
      return now ? (now.preset ?? detectPreset(now.features)) : active();
    },
    /** A preset that is chosen and not saved yet. */
    newPreset: () => {
      const change = request();
      return change?.kind === "preset" ? change.preset : null;
    },
    activePreset: active,
    dirtyLabels,
    saveItems,
    discard: () => setDraft(undefined),
  };
}

export type FeatureDraft = ReturnType<typeof createFeatureDraft>;
