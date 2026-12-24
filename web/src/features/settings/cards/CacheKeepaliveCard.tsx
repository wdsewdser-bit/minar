import { onMount, Show } from "solid-js";
import { DraftPending } from "../../../components/LoadError.tsx";
import { NumberField } from "../../../components/NumberField.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/ui.tsx";
import type { CacheKeepaliveConfig } from "../../../rpc/wire.ts";
import { formatDurationInput, mergeKeepalive, parseDurationInput } from "../../usage/cacheKeepalive.ts";
import { createSettingsDraft } from "../settingsDraft.ts";

export function createKeepaliveDraft(
  load: () => (() => Promise<CacheKeepaliveConfig>) | undefined,
  save: () => ((config: CacheKeepaliveConfig) => Promise<CacheKeepaliveConfig>) | undefined,
) {
  const fromConfig = (c: CacheKeepaliveConfig) => ({
    config: c,
    interval: formatDurationInput(c.keepalive_interval_secs),
    overrides: JSON.stringify(
      {
        providers: c.providers,
        models: c.models,
        provider_keepalive_intervals: c.provider_keepalive_intervals ?? {},
        model_keepalive_intervals: c.model_keepalive_intervals ?? {},
        provider_max_idle_keepalives: c.provider_max_idle_keepalives,
        model_max_idle_keepalives: c.model_max_idle_keepalives,
      },
      null,
      2,
    ),
  });
  const state = createSettingsDraft({
    key: "keepalive",
    label: "提示缓存保活",
    canSave: () => !!save(),
    fields: [
      ["开启空闲保活", (d) => d.config.enabled],
      ["主会话次数上限", (d) => d.config.max_idle_keepalives],
      ["每个子代理次数上限", (d) => d.config.subagent_max_idle_keepalives],
      ["全局保活间隔", (d) => d.interval],
      ["供应商 / 模型 TTL、间隔与次数覆盖（JSON）", (d) => d.overrides],
    ],
    load: () => load()?.().then(fromConfig),
    persist: async (draft, saved) => {
      const parsed = parseDurationInput(draft.interval, { min: 30, max: 604799 });
      if (!parsed.ok) throw new Error(parsed.error);
      const latest = await load()!();
      const config = mergeKeepalive(
        latest,
        saved.config,
        draft.config,
        draft.overrides === saved.overrides ? undefined : draft.overrides,
      );
      if (draft.interval !== saved.interval) config.keepalive_interval_secs = parsed.value;
      return fromConfig(await save()!(config));
    },
  });
  // The model pool and the JSON editor edit the same override maps.
  const preview = () => {
    const [draft, saved] = [state.draft(), state.baseline()];
    if (!draft || !saved) return;
    try {
      return mergeKeepalive(draft.config, saved.config, draft.config, draft.overrides);
    } catch {
      return undefined;
    } // Invalid JSON is reported by the form on save.
  };
  const editOverrides = (config: CacheKeepaliveConfig) => state.edit({ overrides: fromConfig(config).overrides });
  return { ...state, preview, editOverrides };
}

export function CacheKeepaliveSettings(props: { state: ReturnType<typeof createKeepaliveDraft>; saving: boolean }) {
  const s = props.state;
  const { draft, error, busy } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());
  return (
    <section class="keepalive">
      <h3 class="group-h">提示缓存保活</h3>
      <Show when={draft()} fallback={<DraftPending state={s} />}>
        {(c) => (
          <div class="settings-group">
            <SettingsRow
              title="开启空闲保活"
              desc="空闲时按 TTL 发极小请求续住提示缓存；后台任务运行时主会话次数不限（0 仍关闭），任务结束后重新计数。"
            >
              <Toggle
                label="开启空闲保活"
                checked={c().config.enabled}
                disabled={disabled()}
                onChange={(v) => s.edit({ config: { ...c().config, enabled: v } })}
              />
            </SettingsRow>
            <SettingsRow title="主会话次数上限" desc="默认 1，0 = 关闭">
              <NumberField
                label="主会话次数上限"
                min={0}
                max={10000}
                value={c().config.max_idle_keepalives}
                disabled={disabled()}
                onChange={(n) => s.edit({ config: { ...c().config, max_idle_keepalives: n } })}
              />
            </SettingsRow>
            <SettingsRow title="每个子代理次数上限" desc="默认 1">
              <NumberField
                label="每个子代理次数上限"
                min={0}
                max={10000}
                value={c().config.subagent_max_idle_keepalives}
                disabled={disabled()}
                onChange={(n) => s.edit({ config: { ...c().config, subagent_max_idle_keepalives: n } })}
              />
            </SettingsRow>
            <SettingsRow
              title="全局保活间隔"
              desc="留空按 TTL 自动计算；下限 30 秒，支持 5m / 1h / 秒数（若 ≥ 对应 TTL 则回退自动）"
            >
              <input
                class="ctx-win-input"
                aria-label="全局保活间隔"
                type="text"
                placeholder="自动"
                value={c().interval}
                disabled={disabled()}
                onInput={(e) => s.edit({ interval: e.currentTarget.value })}
              />
            </SettingsRow>
            <details class="advanced inner">
              <summary>供应商 / 模型 TTL、间隔与次数覆盖（JSON）</summary>
              <div class="row stack">
                <div class="row-d">
                  TTL 秒数：0 = 关闭、300 = 5 分钟、3600 = 1
                  小时，也可填自定义秒数；模型覆盖优先于供应商。例：providers: {'{"anthropic":300}'}；models:{" "}
                  {'{"chatgpt":{"模型ID":3600}}'}。完整字段见 docs/cache-keepalive.md。
                </div>
                <textarea
                  aria-label="供应商/模型 TTL 和次数覆盖"
                  class="code-input"
                  rows={10}
                  value={c().overrides}
                  disabled={disabled()}
                  onInput={(e) => s.edit({ overrides: e.currentTarget.value })}
                />
              </div>
            </details>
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
