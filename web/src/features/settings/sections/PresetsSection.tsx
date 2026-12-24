import { For, Show } from "solid-js";
import { Icon } from "../../../components/Icon.tsx";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import type { FeaturePreset } from "../../../types.ts";
import type { SystemHealthInfo } from "../../usage/systemHealth.ts";
import type { FeatureDraft } from "../drafts/createFeatureDraft.ts";
import { PRESET_META } from "../featureMeta.ts";

const PRESET_TITLE: Record<FeaturePreset, string> = {
  ultra_saver: "ultra_saver · compact_2",
  balanced: "balanced · classic_tools",
  vanilla_classic: "vanilla_classic · classic_tools",
};

export function PresetsSection(props: {
  features: FeatureDraft;
  systemHealth?: SystemHealthInfo | null;
  onOpenAdvanced: () => void;
}) {
  return (
    <div class="settings-stack">
      <Show when={props.features.unsupported()}>
        <p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p>
      </Show>

      <SettingsCard
        title="工作模式预设"
        sub="一键切换工具面形态与上下文优化策略；保存后对新会话及支持热更新的运行态生效。"
        aside={
          <Show when={props.features.preset() === null}>
            <span class="micro-badge accent">自定义组合</span>
          </Show>
        }
      >
        <div class="settings-preset-grid">
          <For each={PRESET_META}>
            {(preset) => {
              const active = () => props.features.preset() === preset.id;
              return (
                <button
                  type="button"
                  class={`settings-preset-card${active() ? " active" : ""}`}
                  title={PRESET_TITLE[preset.id]}
                  aria-pressed={active()}
                  disabled={props.features.unsupported()}
                  onClick={() => props.features.choosePreset(preset.id)}
                >
                  <div class="settings-preset-top">
                    <strong>{preset.zh}</strong>
                    <span class="settings-preset-radio" aria-hidden="true" />
                  </div>
                  <p class="settings-preset-desc">{preset.descZh}</p>
                  <div class="settings-chip-row">
                    <For each={preset.highlights}>{(tag) => <span class="micro-badge">{tag}</span>}</For>
                  </div>
                </button>
              );
            }}
          </For>
        </div>

        <Show when={PRESET_META.find((p) => p.id === props.features.newPreset())}>
          {(preset) => <p class="settings-hint-ok">已在草稿中选中预设「{preset().zh}」，点击底部“保存”后生效。</p>}
        </Show>

        <div class="settings-card-foot">
          <span class="muted">需要微调单项开关、换窗阈值、图片留存或缓存保活？</span>
          <button type="button" class="btn-link" onClick={props.onOpenAdvanced}>
            <span>前往「功能与上下文」</span>
            <Icon name="chevron" size={14} />
          </button>
        </div>
      </SettingsCard>

      <Show when={props.systemHealth}>
        {(health) => (
          <SettingsCard
            title="宿主运行状态"
            sub="实时磁盘空间、SQLite 存储与热更新就绪状态。"
            aside={
              <span class={`micro-badge${health().hotDeployReady ? " ok" : " warn"}`}>
                {health().hotDeployReady ? "热更新就绪" : health().hotDraining ? "热切换排空中" : "热更新等待"}
              </span>
            }
          >
            <div class="settings-health-grid">
              <For each={health().volumes}>
                {(vol) => (
                  <div class="settings-metric">
                    <div class="settings-metric-top">
                      <span class="settings-metric-k">{vol.label}</span>
                      <span
                        class={`mono settings-metric-v${vol.severity === "critical" ? " danger-text" : vol.severity === "warn" ? " warn-text" : ""}`}
                      >
                        剩余 {vol.freeLabel}
                      </span>
                    </div>
                    <Show when={vol.usedPercent !== null}>
                      <div class="settings-bar" aria-hidden="true">
                        <i
                          class={`sev-${vol.severity}`}
                          style={{ width: `${Math.min(100, Math.max(0, vol.usedPercent!))}%` }}
                        />
                      </div>
                    </Show>
                    <div class="settings-metric-sub mono">
                      {vol.totalLabel ? `总容量 ${vol.totalLabel}` : ""}
                      {vol.usedPercent !== null ? ` · 已用 ${vol.usedPercent}%` : ""}
                    </div>
                  </div>
                )}
              </For>

              <div class="settings-metric">
                <div class="settings-metric-top">
                  <span class="settings-metric-k">SQLite 数据库</span>
                  <span class="mono settings-metric-v">{health().dbLabel ?? "—"}</span>
                </div>
                <div class="settings-metric-sub mono">
                  Schema {health().schemaVersion ? `v${health().schemaVersion}` : "—"}
                  {health().readPoolSize
                    ? ` · 读池 ${health().rpcReadSlotsAvailable ?? health().readPoolSize}/${health().readPoolSize}`
                    : ""}
                </div>
              </div>

              <div class="settings-metric">
                <div class="settings-metric-top">
                  <span class="settings-metric-k">活跃运行态</span>
                  <span class="mono settings-metric-v">
                    {health().activeTurns} 回合 · {health().runningSubagents} 子代理
                  </span>
                </div>
                <div class="settings-metric-sub mono">
                  作业 {health().runningBackgroundJobs} · 守护 {health().runningDaemons}
                  {health().backendCommit ? ` · #${health().backendCommit!.slice(0, 8)}` : ""}
                </div>
              </div>
            </div>

            <Show when={health().blockingReason}>{(reason) => <p class="inline-alert">{reason()}</p>}</Show>
          </SettingsCard>
        )}
      </Show>
    </div>
  );
}
