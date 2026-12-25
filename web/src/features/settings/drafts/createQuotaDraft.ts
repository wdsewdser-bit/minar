import { t } from "../../../i18n/translate.ts";
import type { QuotaAutomationConfig } from "../../../types.ts";
import { createSettingsDraft } from "./createSettingsDraft.ts";

export interface QuotaSource {
  loadQuotaAutomation?: () => Promise<QuotaAutomationConfig>;
  saveQuotaAutomation?: (config: QuotaAutomationConfig) => Promise<QuotaAutomationConfig>;
}

/** What happens when a subscription is nearly used up. */
export function createQuotaDraft(props: QuotaSource) {
  const fromConfig = (value: QuotaAutomationConfig) => ({
    enabled: value.enabled,
    threshold: String(value.threshold_percent),
    creditsFallback: !!value.credits_fallback,
  });
  const state = createSettingsDraft({
    key: "quota_automation",
    label: t("Quota automation"),
    canSave: () => !!props.saveQuotaAutomation,
    fields: [
      [t("Use the quota automation"), (d) => d.enabled],
      [t("Limit for the used quota (%)"), (d) => d.threshold],
      [t("Use credits when the quota of the subscription is used up"), (d) => d.creditsFallback],
    ],
    load: () => props.loadQuotaAutomation?.().then(fromConfig),
    persist: async (draft) => {
      const percent = Number(draft.threshold);
      if (!Number.isInteger(percent) || percent < 1 || percent > 100)
        throw new Error(t("Enter a whole percentage from 1 to 100."));
      return fromConfig(
        await props.saveQuotaAutomation!({
          enabled: draft.enabled,
          threshold_percent: percent,
          credits_fallback: draft.creditsFallback,
        }),
      );
    },
  });
  return { ...state, available: () => !!props.loadQuotaAutomation };
}

export type QuotaDraft = ReturnType<typeof createQuotaDraft>;
