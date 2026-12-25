import { t } from "../../../i18n/translate.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";

export const DECISION_WARM_INTERVAL_MS = 30_000;

/** Warms the decision service up when the composer gets the focus: once per interval, and a failure is not reported. */
export function createDecisionWarmer(
  warm: () => Promise<unknown>,
  intervalMs = DECISION_WARM_INTERVAL_MS,
  now: () => number = () => Date.now(),
): () => boolean {
  let last = Number.NEGATIVE_INFINITY;
  return () => {
    const at = now();
    if (at - last < intervalMs) return false;
    last = at;
    void warm().catch(() => {});
    return true;
  };
}

/** Whether a setting that is on asks the decision service. */
export const usesDecisionApi = (settings: DecisionSettings): boolean =>
  settings.prefetch_backend === "gemini" || !!settings.early_stop || !!settings.auto_tier;

export function decisionNotice(settings: DecisionSettings): string | null {
  if (!usesDecisionApi(settings) && !settings.auto_tier_shadow) return null;
  return settings.reason ?? (settings.configured ? null : t("No key is set up, or the decision API is not set up"));
}

export function prefetchAutoOffNotice(settings: DecisionSettings): string | null {
  const ao = settings.prefetch_auto_off;
  if (!ao?.active) return null;
  return (
    ao.reason ||
    t(
      "The last {n} prefetches cost more than they saved (net {net}), so the decision API was switched off for prefetch",
      { n: ao.samples, net: ao.net },
    )
  );
}

type ReadOnlyKey = "configured" | "reason" | "keys" | "saved_keys" | "environment_keys" | "prefetch_auto_off";

type EditableKey = Exclude<keyof DecisionSettings, ReadOnlyKey>;

/** The settings that this page changes: the name in the list of unsaved changes, and the value where the server sent none. */
const EDITABLE: { [K in EditableKey]-?: [label: string, missing?: DecisionSettings[K]] } = {
  auto_tier: [t("Automatic decisions"), false],
  auto_tier_mode: [t("Automatic mode"), "effort"],
  auto_tier_shadow: [t("Shadow mode"), false],
  tier_upgrade_threshold: [t("Confidence needed to go up"), 0.6],
  tier_downgrade_threshold: [t("Confidence needed to go down"), 0.85],
  tier_slump_protection_turns: [t("Protected turns after the low tier got stuck"), 3],
  tier_downgrade_confirmations: [t("Caution before going down"), 2],
  api_key_env: [t("Name of the environment variable")],
  prefetch_backend: [t("Backend for the prefetch decision")],
  prefetch_mode: [t("Kind of prefetch")],
  prefetch_subagent_timeout_ms: [t("Time limit of the subagent")],
  early_stop_threshold: [t("Limit for going on"), 0.9],
  early_stop_timeout_ms: [t("Time limit for the decision at the end of a turn"), 6000],
  early_stop: [t("Go on once after an early stop"), false],
  prefetch_next: [t("Second stage of the cheap prefetch (development)"), false],
  prefetch_cost_gate: [t("Check of the net cost (development)"), true],
  prefetch_prices: [t("Automation")],
  prefetch_auto_off_window: [t("Turns counted for switching off by itself"), 50],
  prefetch_threshold: [t("Limit for a prefetch")],
  relevance_threshold: [t("Limit for relevant files")],
  max_files: [t("Automation")],
  timeout_ms: [t("Automation")],
  prefetch_locate: [t("Automation")],
};

const EDITABLE_KEYS = Object.keys(EDITABLE) as EditableKey[];

type DecisionPatch = Required<Omit<Pick<DecisionSettings, EditableKey>, "prefetch_prices">> &
  Pick<DecisionSettings, "prefetch_prices">;

export function decisionPatch(settings: DecisionSettings): DecisionPatch {
  const values = EDITABLE_KEYS.map((key) => [key, settings[key] ?? EDITABLE[key][1]] as const);
  return Object.fromEntries(values.filter(([, value]) => value !== undefined)) as DecisionPatch;
}

/** The names of the settings that differ from the saved ones. */
export function changedDecisionLabels(draft: DecisionSettings, saved: DecisionSettings): string[] {
  const next = decisionPatch(draft);
  const now = decisionPatch(saved);
  const changed = EDITABLE_KEYS.filter((key) => JSON.stringify(next[key]) !== JSON.stringify(now[key]));
  return [...new Set(changed.map((key) => EDITABLE[key][0]))];
}
