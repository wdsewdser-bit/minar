import { For, Show, createSignal } from "solid-js";
import { isMethodUnsupported } from "./state.tsx";
import {
  FEATURE_FLAGS_META,
  PRESET_META,
  TIER_LABELS,
  TIER_ORDER,
  THINKING_LEVELS,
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
  tiers: TierBindingInfo[];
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

  const providers = () => {
    const set = new Set<string>(["agy", "claude-bridge", "deepseek", "anthropic", "openai"]);
    for (const m of props.availableModels) set.add(m.provider_id);
    for (const t of props.tiers) {
      set.add(t.primary.provider_id);
      if (t.fallback) set.add(t.fallback.provider_id);
    }
    return Array.from(set);
  };

  const modelsForProvider = (providerId: string) => {
    const filtered = props.availableModels.filter((m) => m.provider_id === providerId);
    return filtered.length > 0
      ? filtered.map((m) => m.model_id)
      : ["default"];
  };

  const handleTierFieldChange = async (
    tier: Tier,
    role: "primary" | "fallback",
    field: keyof TierBindingTarget,
    value: string,
  ) => {
    const current = props.tiers.find((t) => t.tier === tier);
    if (!current) return;
    const baseTarget: TierBindingTarget =
      role === "primary"
        ? { ...current.primary }
        : current.fallback
          ? { ...current.fallback }
          : { provider_id: "agy", model_id: "gemini-4-hydrogen-high", default_thinking: "medium" };

    const updatedTarget: TierBindingTarget = {
      ...baseTarget,
      [field]: value,
    };
    if (field === "provider_id") {
      const models = modelsForProvider(value);
      if (!models.includes(updatedTarget.model_id)) {
        updatedTarget.model_id = models[0] ?? "default";
      }
    }

    const nextTiers = updateTierBinding(props.tiers, tier, role, updatedTarget);
    const nextBinding = nextTiers.find((t) => t.tier === tier)!;
    setSavingKey(`tier:${tier}`);
    setFeedback(null);
    try {
      await props.onSaveTier(scope(), nextBinding);
      setFeedback(`已保存档位 / Saved tier: ${tier}`);
    } catch (err) {
      setFeedback(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingKey(null);
    }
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

      <Show when={feedback()}>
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

                  <div class="tier-row">
                    <span class="role-label">主 / Primary</span>
                    <select
                      disabled={tierUnavailable()}
                      value={binding().primary.provider_id}
                      onChange={(e) =>
                        handleTierFieldChange(tierName, "primary", "provider_id", e.currentTarget.value)
                      }
                    >
                      <For each={providers()}>
                        {(p) => <option value={p}>{p}</option>}
                      </For>
                    </select>
                    <input
                      type="text"
                      disabled={tierUnavailable()}
                      value={binding().primary.model_id}
                      list={`models-${binding().primary.provider_id}`}
                      onChange={(e) =>
                        handleTierFieldChange(tierName, "primary", "model_id", e.currentTarget.value)
                      }
                    />
                    <select
                      disabled={tierUnavailable()}
                      value={binding().primary.default_thinking}
                      onChange={(e) =>
                        handleTierFieldChange(tierName, "primary", "default_thinking", e.currentTarget.value)
                      }
                    >
                      <For each={THINKING_LEVELS}>
                        {(lvl) => <option value={lvl}>thinking: {lvl}</option>}
                      </For>
                    </select>
                  </div>

                  <div class="tier-row">
                    <span class="role-label">备 / Fallback</span>
                    <Show
                      when={binding().fallback}
                      fallback={
                        <button
                          type="button"
                          class="btn-secondary btn-sm"
                          disabled={tierUnavailable()}
                          onClick={() =>
                            handleTierFieldChange(tierName, "fallback", "provider_id", "agy")
                          }
                        >
                          + 添加备选 / Add Fallback
                        </button>
                      }
                    >
                      {(fb) => (
                        <>
                          <select
                            disabled={tierUnavailable()}
                            value={fb().provider_id}
                            onChange={(e) =>
                              handleTierFieldChange(tierName, "fallback", "provider_id", e.currentTarget.value)
                            }
                          >
                            <For each={providers()}>
                              {(p) => <option value={p}>{p}</option>}
                            </For>
                          </select>
                          <input
                            type="text"
                            disabled={tierUnavailable()}
                            value={fb().model_id}
                            onChange={(e) =>
                              handleTierFieldChange(tierName, "fallback", "model_id", e.currentTarget.value)
                            }
                          />
                          <select
                            disabled={tierUnavailable()}
                            value={fb().default_thinking}
                            onChange={(e) =>
                              handleTierFieldChange(tierName, "fallback", "default_thinking", e.currentTarget.value)
                            }
                          >
                            <For each={THINKING_LEVELS}>
                              {(lvl) => <option value={lvl}>thinking: {lvl}</option>}
                            </For>
                          </select>
                          <button
                            type="button"
                            class="btn-secondary btn-sm"
                            disabled={tierUnavailable()}
                            onClick={() => handleClearFallback(tierName)}
                          >
                            清除 / Clear
                          </button>
                        </>
                      )}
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
