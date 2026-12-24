import { For, Show } from "solid-js";
import { applyPreset, PRESET_META } from "../settingsCore.ts";
import type { SystemHealthInfo } from "../systemHealth.ts";
import type { FeaturePreset, HarnessFeatures } from "../types.ts";
import { Icon } from "../ui.tsx";

const PRESET_TITLE: Record<FeaturePreset, string> = {
  ultra_saver: "ultra_saver · compact_2",
  balanced: "balanced · classic_tools",
  vanilla_classic: "vanilla_classic · classic_tools",
};

export function PresetsSection(props: {
  featuresUnavailable: boolean;
  currentPreset: FeaturePreset | null;
  presetDraft: FeaturePreset | null;
  isPresetRequest: boolean;
  systemHealth?: SystemHealthInfo | null;
  onSelectPreset: (preset: FeaturePreset, features: HarnessFeatures) => void;
  onOpenAdvanced: () => void;
}) {
  return (
    <div class="settings-v2-stack">
      <Show when={props.featuresUnavailable}>
        <p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p>
      </Show>

      <section class="sv2-card">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">工作模式预设</h3>
            <p class="sv2-card-sub">一键切换工具面形态与上下文优化策略；保存后对新会话及支持热更新的运行态生效。</p>
          </div>
          <Show when={props.currentPreset === null}>
            <span class="micro-badge accent">自定义组合</span>
          </Show>
        </div>

        <div class="sv2-preset-grid">
          <For each={PRESET_META}>
            {(preset) => {
              const active = () => props.currentPreset === preset.id;
              return (
                <button
                  type="button"
                  class={`sv2-preset-card${active() ? " active" : ""}`}
                  title={PRESET_TITLE[preset.id]}
                  aria-pressed={active()}
                  disabled={props.featuresUnavailable}
                  onClick={() => props.onSelectPreset(preset.id, applyPreset(preset.id))}
                >
                  <div class="sv2-preset-top">
                    <strong>{preset.zh}</strong>
                    <span class="sv2-preset-radio" aria-hidden="true" />
                  </div>
                  <p class="sv2-preset-desc">{preset.descZh}</p>
                  <div class="sv2-chip-row">
                    <For each={preset.highlights}>{(tag) => <span class="micro-badge">{tag}</span>}</For>
                  </div>
                </button>
              );
            }}
          </For>
        </div>

        <Show when={props.presetDraft && props.isPresetRequest}>
          <p class="sv2-hint-ok">
            已在草稿中选中预设「{PRESET_META.find((p) => p.id === props.presetDraft)?.zh}」，点击底部“保存”后生效。
          </p>
        </Show>

        <div class="sv2-card-foot">
          <span class="muted">需要微调单项开关、换窗阈值、图片留存或缓存保活？</span>
          <button type="button" class="btn-link" onClick={props.onOpenAdvanced}>
            <span>前往「功能与上下文」</span>
            <Icon name="chevron" size={14} />
          </button>
        </div>
      </section>

      <Show when={props.systemHealth}>
        {(health) => (
          <section class="sv2-card">
            <div class="sv2-card-head">
              <div>
                <h3 class="sv2-card-title">宿主运行状态</h3>
                <p class="sv2-card-sub">实时磁盘空间、SQLite 存储与热更新就绪状态。</p>
              </div>
              <span class={`micro-badge${health().hotDeployReady ? " ok" : " warn"}`}>
                {health().hotDeployReady ? "热更新就绪" : health().hotDraining ? "热切换排空中" : "热更新等待"}
              </span>
            </div>

            <div class="sv2-health-grid">
              <For each={health().volumes}>
                {(vol) => (
                  <div class="sv2-metric">
                    <div class="sv2-metric-top">
                      <span class="sv2-metric-k">{vol.label}</span>
                      <span
                        class={`mono sv2-metric-v${vol.severity === "critical" ? " danger-text" : vol.severity === "warn" ? " warn-text" : ""}`}
                      >
                        剩余 {vol.freeLabel}
                      </span>
                    </div>
                    <Show when={vol.usedPercent !== null}>
                      <div class="sv2-bar" aria-hidden="true">
                        <i
                          class={`sev-${vol.severity}`}
                          style={{ width: `${Math.min(100, Math.max(0, vol.usedPercent!))}%` }}
                        />
                      </div>
                    </Show>
                    <div class="sv2-metric-sub mono">
                      {vol.totalLabel ? `总容量 ${vol.totalLabel}` : ""}
                      {vol.usedPercent !== null ? ` · 已用 ${vol.usedPercent}%` : ""}
                    </div>
                  </div>
                )}
              </For>

              <div class="sv2-metric">
                <div class="sv2-metric-top">
                  <span class="sv2-metric-k">SQLite 数据库</span>
                  <span class="mono sv2-metric-v">{health().dbLabel ?? "—"}</span>
                </div>
                <div class="sv2-metric-sub mono">
                  Schema {health().schemaVersion ? `v${health().schemaVersion}` : "—"}
                  {health().readPoolSize
                    ? ` · 读池 ${health().rpcReadSlotsAvailable ?? health().readPoolSize}/${health().readPoolSize}`
                    : ""}
                </div>
              </div>

              <div class="sv2-metric">
                <div class="sv2-metric-top">
                  <span class="sv2-metric-k">活跃运行态</span>
                  <span class="mono sv2-metric-v">
                    {health().activeTurns} 回合 · {health().runningSubagents} 子代理
                  </span>
                </div>
                <div class="sv2-metric-sub mono">
                  作业 {health().runningBackgroundJobs} · 守护 {health().runningDaemons}
                  {health().backendCommit ? ` · #${health().backendCommit!.slice(0, 8)}` : ""}
                </div>
              </div>
            </div>

            <Show when={health().blockingReason}>{(reason) => <p class="inline-alert">{reason()}</p>}</Show>
          </section>
        )}
      </Show>
    </div>
  );
}
