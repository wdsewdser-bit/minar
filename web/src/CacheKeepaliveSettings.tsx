import { onMount, Show } from "solid-js";
import {
  type CacheKeepaliveConfig,
  formatDurationInput,
  mergeKeepalive,
  parseDurationInput,
} from "./cacheKeepaliveCore.ts";
import { createSettingsDraft } from "./settingsDraft.ts";
import { Toggle } from "./ui.tsx";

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
  let baseline: ReturnType<typeof fromConfig> | undefined;
  const remember = (config: CacheKeepaliveConfig) => (baseline = fromConfig(config));
  const state = createSettingsDraft({
    key: "keepalive",
    label: "提示缓存保活",
    canSave: () => !!save(),
    load: () => load()?.().then(remember),
    persist: async (draft) => {
      const parsed = parseDurationInput(draft.interval, { min: 30, max: 604799 });
      if (!parsed.ok) throw new Error(parsed.error);
      const saved = baseline!;
      const latest = await load()!();
      const config = mergeKeepalive(
        latest,
        saved.config,
        draft.config,
        draft.overrides === saved.overrides ? undefined : draft.overrides,
      );
      if (draft.interval !== saved.interval) config.keepalive_interval_secs = parsed.value;
      return remember(await save()!(config));
    },
  });
  const dirtyLabels = () => {
    const draft = state.draft();
    if (!state.dirty() || !draft || !baseline) return [];
    return [
      ...(draft.config.enabled !== baseline.config.enabled ? ["开启空闲保活"] : []),
      ...(draft.config.max_idle_keepalives !== baseline.config.max_idle_keepalives ? ["主会话次数上限"] : []),
      ...(draft.config.subagent_max_idle_keepalives !== baseline.config.subagent_max_idle_keepalives
        ? ["每个子代理次数上限"]
        : []),
      ...(draft.interval !== baseline.interval ? ["全局保活间隔"] : []),
      ...(draft.overrides !== baseline.overrides ? ["供应商 / 模型 TTL、间隔与次数覆盖（JSON）"] : []),
    ];
  };
  // The model pool and the JSON editor edit the same override maps.
  const preview = () => {
    const draft = state.draft();
    if (!draft || !baseline) return;
    try {
      return mergeKeepalive(draft.config, baseline.config, draft.config, draft.overrides);
    } catch {
      return undefined;
    } // Invalid JSON is reported by the form on save.
  };
  const editOverrides = (config: CacheKeepaliveConfig) => state.edit({ overrides: fromConfig(config).overrides });
  return { ...state, dirtyLabels, preview, editOverrides };
}

export function CacheKeepaliveSettings(props: {
  state: ReturnType<typeof createKeepaliveDraft>;
  onSave: () => void;
  saving: boolean;
}) {
  const s = props.state;
  const { draft, error, saved, busy } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());
  return (
    <section class="keepalive">
      <h3 class="group-h">提示缓存保活</h3>
      <Show when={draft()} fallback={<p class="muted">{error() || "正在读取服务端设置…"}</p>}>
        {(c) => (
          <div class="settings-group">
            <div class="row">
              <div class="row-l">
                <div>开启空闲保活</div>
                <div class="row-d">
                  空闲时按 TTL 发极小请求续住提示缓存；后台任务运行时主会话次数不限（0 仍关闭），任务结束后重新计数。
                </div>
              </div>
              <Toggle
                label="开启空闲保活"
                checked={c().config.enabled}
                disabled={disabled()}
                onChange={(v) => s.edit({ config: { ...c().config, enabled: v } })}
              />
            </div>
            <div class="row">
              <div class="row-l">
                <div>主会话次数上限</div>
                <div class="row-d">默认 1，0 = 关闭</div>
              </div>
              <input
                class="num"
                aria-label="主会话次数上限"
                type="number"
                min="0"
                max="10000"
                value={c().config.max_idle_keepalives}
                disabled={disabled()}
                onInput={(e) =>
                  s.edit({ config: { ...c().config, max_idle_keepalives: Number(e.currentTarget.value) } })
                }
              />
            </div>
            <div class="row">
              <div class="row-l">
                <div>每个子代理次数上限</div>
                <div class="row-d">默认 1</div>
              </div>
              <input
                class="num"
                aria-label="每个子代理次数上限"
                type="number"
                min="0"
                max="10000"
                value={c().config.subagent_max_idle_keepalives}
                disabled={disabled()}
                onInput={(e) =>
                  s.edit({ config: { ...c().config, subagent_max_idle_keepalives: Number(e.currentTarget.value) } })
                }
              />
            </div>
            <div class="row">
              <div class="row-l">
                <div>全局保活间隔</div>
                <div class="row-d">
                  留空按 TTL 自动计算；下限 30 秒，支持 5m / 1h / 秒数（若 ≥ 对应 TTL 则回退自动）
                </div>
              </div>
              <input
                class="ctx-win-input"
                aria-label="全局保活间隔"
                type="text"
                placeholder="自动"
                value={c().interval}
                disabled={disabled()}
                onInput={(e) => s.edit({ interval: e.currentTarget.value })}
              />
            </div>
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
            <div class="row">
              <span class="muted">{saved() ? "已保存" : s.dirty() ? "有未保存的保活改动" : "修改后点保存才生效"}</span>
              <span class="spacer" />
              <button
                type="button"
                class="btn-primary btn-sm"
                disabled={disabled() || !s.dirty()}
                onClick={() => props.onSave()}
              >
                {busy() ? "保存中…" : "保存保活设置"}
              </button>
            </div>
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
