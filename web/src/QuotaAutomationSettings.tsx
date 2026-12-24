import { onMount, Show } from "solid-js";
import { DraftPending } from "./components/LoadError.tsx";
import { SettingsRow } from "./components/SettingsCard.tsx";
import { createSettingsDraft } from "./settingsDraft.ts";
import { Toggle } from "./ui.tsx";

export interface QuotaAutomationConfig {
  enabled: boolean;
  threshold_percent: number;
  credits_fallback: boolean;
}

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

export function QuotaAutomationSettings(props: { state: ReturnType<typeof createQuotaDraft>; saving: boolean }) {
  const s = props.state;
  const { draft: config, busy, error } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());

  return (
    <section>
      <h3 class="group-h">额度收尾与自动唤醒</h3>
      <Show when={config()} fallback={<DraftPending state={s} />}>
        {(draft) => (
          <div class="settings-group">
            <SettingsRow
              title="开启额度自动化"
              desc="5 小时额度达到阈值时安排收尾，周额度达到阈值时请求交接；收尾或额度被拒后，在重置 90 秒后恢复。供应商故障暂停时不唤醒。"
            >
              <Toggle
                label="开启额度自动化"
                checked={draft().enabled}
                disabled={disabled()}
                onChange={(enabled) => s.edit({ enabled })}
              />
            </SettingsRow>
            <SettingsRow title="额度使用阈值（%）" desc="默认 90%，同时适用于 5 小时和周额度。">
              <input
                type="number"
                min="1"
                max="100"
                step="1"
                class="num"
                aria-label="额度使用阈值（%）"
                value={draft().threshold}
                disabled={disabled()}
                onInput={(e) => s.edit({ threshold: e.currentTarget.value })}
              />
            </SettingsRow>
            <SettingsRow
              title="订阅额度用尽时使用积分"
              desc="所有账号订阅额度都用完时，改用有积分的账号继续（会消耗积分）；订阅额度恢复后自动切回。默认关闭。"
            >
              <Toggle
                label="订阅额度用尽时使用积分"
                checked={draft().creditsFallback}
                disabled={disabled()}
                onChange={(creditsFallback) => s.edit({ creditsFallback })}
              />
            </SettingsRow>
            <Show when={error()}>
              <p class="inline-alert" role="alert">
                {error()}
              </p>
            </Show>
          </div>
        )}
      </Show>
    </section>
  );
}
