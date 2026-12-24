import { onMount, Show } from "solid-js";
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
  let baseline: ReturnType<typeof fromConfig> | undefined;
  const remember = (config: QuotaAutomationConfig) => (baseline = fromConfig(config));
  const state = createSettingsDraft({
    key: "quota_automation",
    label: "额度自动化",
    canSave: () => !!save(),
    load: () => load()?.().then(remember),
    persist: async (draft) => {
      const percent = Number(draft.threshold);
      if (!Number.isInteger(percent) || percent < 1 || percent > 100) throw new Error("请输入 1–100 的整数百分比。");
      return remember(
        await save()!({ enabled: draft.enabled, threshold_percent: percent, credits_fallback: draft.creditsFallback }),
      );
    },
  });
  const dirtyLabels = () => {
    const draft = state.draft();
    if (!state.dirty() || !draft || !baseline) return [];
    return [
      ...(draft.enabled !== baseline.enabled ? ["开启额度自动化"] : []),
      ...(draft.threshold !== baseline.threshold ? ["额度使用阈值（%）"] : []),
      ...(draft.creditsFallback !== baseline.creditsFallback ? ["订阅额度用尽时使用积分"] : []),
    ];
  };
  return { ...state, dirtyLabels };
}

export function QuotaAutomationSettings(props: {
  state: ReturnType<typeof createQuotaDraft>;
  onSave: () => void;
  saving: boolean;
}) {
  const s = props.state;
  const { draft: config, busy, error, saved } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());

  return (
    <section>
      <h3 class="group-h">额度收尾与自动唤醒</h3>
      <Show
        when={config()}
        fallback={
          <Show when={!error()}>
            <p class="muted">正在读取服务端设置…</p>
          </Show>
        }
      >
        {(draft) => (
          <div class="settings-group">
            <div class="row">
              <div class="row-l">
                <div>开启额度自动化</div>
                <div class="row-d">
                  5 小时额度达到阈值时安排收尾，周额度达到阈值时请求交接；收尾或额度被拒后，在重置 90
                  秒后恢复。供应商故障暂停时不唤醒。
                </div>
              </div>
              <Toggle
                label="开启额度自动化"
                checked={draft().enabled}
                disabled={disabled()}
                onChange={(enabled) => s.edit({ enabled })}
              />
            </div>
            <div class="row">
              <div class="row-l">
                <div>额度使用阈值（%）</div>
                <div class="row-d">默认 90%，同时适用于 5 小时和周额度。</div>
              </div>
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
            </div>
            <div class="row">
              <div class="row-l">
                <div>订阅额度用尽时使用积分</div>
                <div class="row-d">
                  所有账号订阅额度都用完时，改用有积分的账号继续（会消耗积分）；订阅额度恢复后自动切回。默认关闭。
                </div>
              </div>
              <Toggle
                label="订阅额度用尽时使用积分"
                checked={draft().creditsFallback}
                disabled={disabled()}
                onChange={(creditsFallback) => s.edit({ creditsFallback })}
              />
            </div>
            <div class="row">
              <span class="muted">{saved() ? "已保存" : s.dirty() ? "有未保存的额度改动" : "保存后生效"}</span>
              <span class="spacer" />
              <button
                type="button"
                class="btn-primary btn-sm"
                disabled={disabled() || !s.dirty()}
                onClick={() => props.onSave()}
              >
                {busy() ? "保存中…" : "保存额度设置"}
              </button>
            </div>
          </div>
        )}
      </Show>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
    </section>
  );
}
