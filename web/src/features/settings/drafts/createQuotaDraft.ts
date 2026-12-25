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
    label: "额度自动化",
    canSave: () => !!props.saveQuotaAutomation,
    fields: [
      ["开启额度自动化", (d) => d.enabled],
      ["额度使用阈值（%）", (d) => d.threshold],
      ["订阅额度用尽时使用积分", (d) => d.creditsFallback],
    ],
    load: () => props.loadQuotaAutomation?.().then(fromConfig),
    persist: async (draft) => {
      const percent = Number(draft.threshold);
      if (!Number.isInteger(percent) || percent < 1 || percent > 100) throw new Error("请输入 1–100 的整数百分比。");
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
