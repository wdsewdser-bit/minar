import { onMount, Show } from "solid-js";
import { DraftPending } from "../../../components/LoadError.tsx";
import { NumberField } from "../../../components/NumberField.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/ui.tsx";
import type { createKeepaliveDraft } from "../drafts/createKeepaliveDraft.ts";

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
