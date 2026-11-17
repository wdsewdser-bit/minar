import { For, Show, createSignal } from "solid-js";
import { ModelChoice } from "./ModelChoice.tsx";
import { DecisionSettings } from "./DecisionSettings.tsx";
import type { DecisionSettings as DecisionConfig } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import { isMethodUnsupported } from "./state.tsx";
import {
  FEATURE_FLAGS_META,
  PRESET_META,
  TIER_LABELS,
  TIER_ORDER,
  applyPreset,
  buildTierSetParams,
  detectPreset,
  updateTierBinding,
} from "./settingsCore.ts";
import type {
  FeaturePreset,
  HarnessFeatures,
  ModelPoolItem,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
} from "./types.ts";

export interface SettingsProps {
  loadDecision?: () => Promise<DecisionConfig>;
  saveDecision?: (config: Partial<DecisionConfig>, key?: string) => Promise<DecisionConfig>;
  tiers: TierBindingInfo[];
  providers: ProviderStatus[];
  onConfigure: () => void;
  onRecheck: (id:string) => Promise<void>;
  availableModels: ModelPoolItem[];
  features: HarnessFeatures;
  activePreset: FeaturePreset | null;
  advertisedMethods?: string[];
  unsupportedMethods: Record<string, boolean>;
  onSaveTier: (scope: "machine" | "project", binding: TierBindingInfo) => Promise<void>;
  onApplyPreset: (preset: FeaturePreset, features: HarnessFeatures) => Promise<void>;
  onToggleFeature: (patch: Partial<HarnessFeatures>, nextFeatures: HarnessFeatures) => Promise<void>;
  onClose?: () => void;
}

export function Settings(props: SettingsProps) {
  const [scope, setScope] = createSignal<"machine" | "project">("machine");
  const [savingKey, setSavingKey] = createSignal<string | null>(null);
  const [feedback, setFeedback] = createSignal<string | null>(null);

  const tierUnavailable = () =>
    isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "tier.set");
  const featuresUnavailable = () =>
    isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "features.set");

  const handleTargetChange = async (tier: Tier, role: "primary" | "fallback", target: TierBindingTarget) => {
    const next = updateTierBinding(props.tiers, tier, role, target).find(t=>t.tier===tier)!;
    setSavingKey("tier:"+tier);setFeedback(null);
    try {await props.onSaveTier(scope(),next);setFeedback("已保存 / Saved: "+tier);}catch(e){setFeedback(e instanceof Error?e.message:String(e));}finally{setSavingKey(null);}
  };

  const handleClearFallback = async (tier: Tier) => {
    const nextTiers = updateTierBinding(props.tiers, tier, "fallback", null);
    const nextBinding = nextTiers.find((t) => t.tier === tier)!;
    setSavingKey(`tier:${tier}`);
    try {
      await props.onSaveTier(scope(), nextBinding);
      setFeedback(`已清除备选 / Cleared fallback: ${tier}`);
    } catch (err) {
      setFeedback(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingKey(null);
    }
  };

  const handlePresetClick = async (preset: FeaturePreset) => {
    const nextFeatures = applyPreset(preset);
    setSavingKey(`preset:${preset}`);
    setFeedback(null);
    try {
      await props.onApplyPreset(preset, nextFeatures);
      setFeedback(`已应用预设 / Applied preset: ${preset}`);
    } catch (err) {
      setFeedback(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingKey(null);
    }
  };

  const handleFlagToggle = async (key: keyof HarnessFeatures, value: boolean | string) => {
    const patch = { [key]: value } as Partial<HarnessFeatures>;
    const nextFeatures: HarnessFeatures = { ...props.features, ...patch };
    setSavingKey(`flag:${String(key)}`);
    setFeedback(null);
    try {
      await props.onToggleFeature(patch, nextFeatures);
    } catch (err) {
      setFeedback(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingKey(null);
    }
  };

  const currentPreset = () => props.activePreset ?? detectPreset(props.features);

  return (
    <section class="settings-panel" aria-label="Settings / 设置">
      <div class="panel-header">
        <div>
          <h2>设置 / Settings</h2>
          <p class="muted">四档位模型改绑 & 全功能模块化开关 / 4-Tier Bindings & Feature Flags</p>
        </div>
        <Show when={props.onClose}>
          <button type="button" class="btn-secondary" onClick={() => props.onClose?.()}>
            返回 / Back
          </button>
        </Show>
      </div>

      <Show when={props.loadDecision && props.saveDecision}><DecisionSettings load={props.loadDecision!} save={props.saveDecision!} /></Show>
      <Show when={feedback() }>
        <div class="notice-banner" role="status">
          {feedback()}
        </div>
      </Show>

      <div class="card">
        <div class="card-header">
          <h3>四档位模型绑定 / Four-Tier Model Bindings</h3>
          <div class="row-gap">
            <label class="muted">作用域 / Scope:</label>
            <select
              value={scope()}
              onChange={(e) => setScope(e.currentTarget.value as "machine" | "project")}
            >
              <option value="machine">machine (机器级)</option>
              <option value="project">project (项目级)</option>
            </select>
            <Show when={tierUnavailable()}>
              <span class="badge-warn">tier.set 不可用 / Unavailable (CAPABILITY_UNSUPPORTED)</span>
            </Show>
          </div>
        </div>

        <div class="tier-grid">
          <For each={TIER_ORDER}>
            {(tierName) => {
              const binding = () =>
                props.tiers.find((t) => t.tier === tierName) ?? {
                  tier: tierName,
                  primary: { provider_id: "agy", model_id: "gemini-4-hydrogen-high", default_thinking: "medium" as ThinkingLevel },
                  fallback: null,
                };
              return (
                <div class="tier-card" data-tier={tierName}>
                  <div class="tier-title">
                    <strong>{TIER_LABELS[tierName].zh}</strong>
                    <span class="muted">{TIER_LABELS[tierName].en}</span>
                    <Show when={savingKey() === `tier:${tierName}`}>
                      <span class="muted">保存中...</span>
                    </Show>
                  </div>

                  <div class="tier-row"><span class="role-label">主 / Primary</span>
                    <ModelChoice target={binding().primary} providers={props.providers} disabled={tierUnavailable() || !!savingKey()} onChange={t=>void handleTargetChange(tierName,"primary",t)} onConfigure={props.onConfigure} onRecheck={props.onRecheck}/>
                  </div>
                  <div class="tier-row"><span class="role-label">备 / Fallback</span>
                    <Show when={binding().fallback} fallback={<button disabled={!!savingKey() || !props.providers.some(p=>p.available)} onClick={()=>{const p=props.providers.find(p=>p.available);if(p)void handleTargetChange(tierName,"fallback",{provider_id:p.provider_id,model_id:p.models[0]??"",default_thinking:"off"});}}>添加备选 / Add fallback</button>}>
                      {fb=><><ModelChoice target={fb()} providers={props.providers} disabled={tierUnavailable() || !!savingKey()} onChange={t=>void handleTargetChange(tierName,"fallback",t)} onConfigure={props.onConfigure} onRecheck={props.onRecheck}/><button onClick={()=>void handleClearFallback(tierName)}>清除 / Clear</button></>}
                    </Show>
                  </div>
                </div>
              );
            }}
          </For>
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h3>全功能开关与一键预设 / Feature Flags & Presets</h3>
          <Show when={featuresUnavailable()}>
            <span class="badge-warn">features.set 不可用 / Unavailable (CAPABILITY_UNSUPPORTED)</span>
          </Show>
        </div>

        <div class="preset-row">
          <For each={PRESET_META}>
            {(preset) => (
              <button
                type="button"
                class={currentPreset() === preset.id ? "preset-btn active" : "preset-btn"}
                disabled={featuresUnavailable()}
                onClick={() => handlePresetClick(preset.id)}
              >
                <strong>{preset.zh} / {preset.en}</strong>
                <span class="muted">{preset.descZh}</span>
              </button>
            )}
          </For>
        </div>

        <div class="flags-grid">
          <For each={FEATURE_FLAGS_META}>
            {(flag) => (
              <label class="flag-item">
                <input
                  type="checkbox"
                  disabled={featuresUnavailable()}
                  checked={Boolean(props.features[flag.key])}
                  onChange={(e) => handleFlagToggle(flag.key, e.currentTarget.checked)}
                />
                <span>
                  <strong>{flag.zh}</strong>
                  <small class="muted"> {flag.en} ({flag.key})</small>
                </span>
              </label>
            )}
          </For>

          <div class="flag-item">
            <span>
              <strong>防滑坡模式 / Anti-Slump Mode:</strong>
            </span>
            <select
              disabled={featuresUnavailable()}
              value={props.features.anti_slump_mode ?? "subagent"}
              onChange={(e) => handleFlagToggle("anti_slump_mode", e.currentTarget.value)}
            >
              <option value="subagent">subagent (派发 med 子代理，不换主模型)</option>
              <option value="borrow">borrow (旧版：下一回合临时升 med 档)</option>
            </select>
          </div>

          <div class="flag-item">
            <span>
              <strong>工具面模式 / Tool Surface Mode:</strong>
            </span>
            <select
              disabled={featuresUnavailable()}
              value={props.features.tool_surface_mode}
              onChange={(e) => handleFlagToggle("tool_surface_mode", e.currentTarget.value)}
            >
              <option value="compact_2">compact_2 (极限双工具)</option>
              <option value="classic_tools">classic_tools (经典 8 工具)</option>
            </select>
          </div>
        </div>
      </div>
    </section>
  );
}

export { buildTierSetParams };
