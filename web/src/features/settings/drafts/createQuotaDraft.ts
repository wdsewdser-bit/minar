import type { QuotaAutomationConfig } from "../../../types.ts";
import { createSettingsDraft } from "./createSettingsDraft.ts";

export function createQuotaDraft(
  load: () => (() => Promise<QuotaAutomationConfig>) | undefined,
  save: () => ((config: QuotaAutomationConfig) => Promise<QuotaAutomationConfig>) | undefined,
) {
  const fromConfig = (value: QuotaAutomationConfig) => ({
    enabled: value.enabled,
    threshold: String(value.threshold_percent),
    creditsFallback: !!value.credits_fallback,
  });
  return createSettingsDraft({
    key: "quota_automation",
    label: "额度自动化",
    canSave: () => !!save(),
    fields: [
      ["开启额度自动化", (d) => d.enabled],
      ["额度使用阈值（%）", (d) => d.threshold],
      ["订阅额度用尽时使用积分", (d) => d.creditsFallback],
    ],
    load: () => load()?.().then(fromConfig),
    persist: async (draft) => {
      const percent = Number(draft.threshold);
      if (!Number.isInteger(percent) || percent < 1 || percent > 100) throw new Error("请输入 1–100 的整数百分比。");
      return fromConfig(
        await save()!({ enabled: draft.enabled, threshold_percent: percent, credits_fallback: draft.creditsFallback }),
      );
    },
  });
}
