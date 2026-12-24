import { For, Show } from "solid-js";
import type { createKeepaliveDraft } from "../CacheKeepaliveSettings.tsx";
import { ModelChoice, thinkingLabel } from "../ModelChoice.tsx";
import { ModelPoolDropdown } from "../ModelPool.tsx";
import type { ProviderStatus } from "../providerCore.ts";
import { setUltraRoleTier, TIER_LABELS, TIER_ORDER, ULTRA_ROLES } from "../settingsCore.ts";
import type { createFieldDrafts } from "../settingsDraft.ts";
import type {
  ModelListResponse,
  ModelPoolItem,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
  UltraDefaultTiers,
} from "../types.ts";
import { Icon, Select } from "../ui.tsx";

export interface ModelsSectionProps {
  tiers: TierBindingInfo[];
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  availableModels: ModelPoolItem[];
  scope: "machine" | "project";
  workspaceId?: string;
  onScope: (scope: "machine" | "project") => void;
  projectTierStatus: "loading" | "ready" | "error";
  onRetryProjectTiers: () => void;
  tierRpcUnavailable: boolean;
  tierUnavailable: boolean;
  featuresUnavailable: boolean;
  saving: boolean;
  binding: (tier: Tier) => TierBindingInfo;
  onEditTier: (tier: Tier, role: "primary" | "fallback", target: TierBindingTarget | null) => void;
  onConfigureProviders: () => void;
  onRecheckProvider: (id: string) => Promise<void>;
  listModels?: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setModelEnabled?: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  setGlobalMaxOutput?: (tokens: number | null) => Promise<void>;
  keepalive: ReturnType<typeof createKeepaliveDraft>;
  fields: ReturnType<typeof createFieldDrafts>;
  ultraTiers?: UltraDefaultTiers;
  hasSaveUltra: boolean;
  onEditUltra: (next: UltraDefaultTiers) => void;
}

export function ModelsSection(props: ModelsSectionProps) {
  return (
    <div class="settings-v2-stack">
      <Show when={props.listModels && props.setModelEnabled}>
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">共享模型池</h3>
              <p class="sv2-card-sub">启用或停用可用模型，并按供应商或单模型微调上下文窗口、最大输出与保活 TTL。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <div class="row">
              <ModelPoolDropdown
                load={props.listModels!}
                setEnabled={props.setModelEnabled!}
                setProviderContextWindow={props.setProviderContextWindow}
                setModelContextWindow={props.setModelContextWindow}
                setModelMaxOutput={props.setModelMaxOutput}
                setGlobalMaxOutput={props.setGlobalMaxOutput}
                keepalive={props.keepalive}
                fields={props.fields}
                saving={props.saving}
                bound={
                  new Set(
                    props.tiers.flatMap((t) =>
                      [t.primary, t.fallback].filter(Boolean).map((x) => `${x!.provider_id}/${x!.model_id}`),
                    ),
                  )
                }
              />
            </div>
          </div>
        </section>
      </Show>

      <section class="sv2-card">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">四档位模型绑定</h3>
            <p class="sv2-card-sub">每个档位绑定一个主模型与可选备选模型，可按本机全局或当前项目单独保存。</p>
          </div>
          <Select
            ariaLabel="作用范围"
            placement="bottom-end"
            value={props.scope}
            onChange={(v) => props.onScope(v as "machine" | "project")}
            options={[
              { value: "machine", label: "本机（所有项目）" },
              {
                value: "project",
                label: "当前项目",
                disabled: !props.workspaceId,
                hint: props.workspaceId ? undefined : "请先打开一个项目会话",
              },
            ]}
          />
        </div>

        <Show when={props.tierRpcUnavailable}>
          <p class="inline-alert">当前服务不支持修改档位（tier.set 不可用）</p>
        </Show>
        <Show when={props.scope === "project" && props.projectTierStatus === "loading"}>
          <p class="muted" role="status">
            正在读取项目档位…
          </p>
        </Show>
        <Show when={props.scope === "project" && props.projectTierStatus === "error"}>
          <p class="inline-alert">
            无法读取项目档位。
            <button type="button" class="btn-link" onClick={props.onRetryProjectTiers}>
              重试
            </button>
          </p>
        </Show>

        <div class="tier-grid sv2-tier-grid">
          <For each={TIER_ORDER}>
            {(tier) => (
              <section class="tier-card sv2-tier-card" data-tier={tier}>
                <div class="tier-head">
                  <h4>{TIER_LABELS[tier].zh}</h4>
                </div>
                <div class="tier-row">
                  <span class="tier-k">主模型</span>
                  <div class="tier-v">
                    <ModelChoice
                      target={props.binding(tier).primary}
                      providers={props.providers}
                      pool={props.pool}
                      disabled={props.tierUnavailable || props.saving}
                      onChange={(t) => props.onEditTier(tier, "primary", t)}
                      onConfigure={props.onConfigureProviders}
                      onRecheck={props.onRecheckProvider}
                    />
                  </div>
                </div>
                <div class="tier-row">
                  <span class="tier-k">备选模型</span>
                  <div class="tier-v">
                    <Show
                      when={props.binding(tier).fallback}
                      fallback={
                        <button
                          type="button"
                          class="btn-link"
                          disabled={props.tierUnavailable || props.saving || !props.providers.some((p) => p.available)}
                          onClick={() => {
                            const p = props.providers.find((x) => x.available);
                            if (p) {
                              props.onEditTier(tier, "fallback", {
                                provider_id: p.provider_id,
                                model_id:
                                  props.pool?.find((m) => m.provider_id === p.provider_id)?.model_id ??
                                  p.models[0] ??
                                  "",
                                default_thinking: "off",
                              });
                            }
                          }}
                        >
                          <Icon name="plus" size={14} /> 添加备选
                        </button>
                      }
                    >
                      {(fb) => (
                        <>
                          <ModelChoice
                            target={fb()}
                            providers={props.providers}
                            pool={props.pool}
                            disabled={props.tierUnavailable || props.saving}
                            onChange={(t) => props.onEditTier(tier, "fallback", t)}
                            onConfigure={props.onConfigureProviders}
                            onRecheck={props.onRecheckProvider}
                          />
                          <button
                            type="button"
                            class="btn-ghost btn-sm"
                            disabled={props.tierUnavailable || props.saving}
                            onClick={() => props.onEditTier(tier, "fallback", null)}
                          >
                            清除备选
                          </button>
                        </>
                      )}
                    </Show>
                  </div>
                </div>
              </section>
            )}
          </For>
        </div>
      </section>

      <Show when={props.ultraTiers}>
        {(tiers) => (
          <section class="sv2-card" aria-label="Ultra 角色默认档位">
            <div class="sv2-card-head">
              <div>
                <h3 class="sv2-card-title">Ultra 协作角色默认档位</h3>
                <p class="sv2-card-sub">
                  默认档位保存在本机，按上方选定范围预览生效模型。新建 Ultra
                  主会话或新成员未显式指定档位时使用此处配置。
                </p>
              </div>
            </div>
            <div class="sv2-card-body">
              <For each={ULTRA_ROLES}>
                {([role, label]) => {
                  const target = () => props.binding(tiers()[role]).primary;
                  return (
                    <div class="row" data-ultra-role={role}>
                      <div class="row-l">
                        <div>{label}</div>
                        <div class="row-d">
                          {target().model_id
                            ? `${target().provider_id}/${target().model_id} · 默认思考：${thinkingLabel(target().default_thinking)}`
                            : "该档位未绑定模型"}
                        </div>
                      </div>
                      <Select
                        ariaLabel={`${label}默认档位`}
                        value={tiers()[role]}
                        options={TIER_ORDER.map((t) => ({ value: t, label: TIER_LABELS[t].zh }))}
                        disabled={props.saving || props.featuresUnavailable || !props.hasSaveUltra}
                        onChange={(t) => props.onEditUltra(setUltraRoleTier(tiers(), role, t as Tier))}
                      />
                    </div>
                  );
                }}
              </For>
            </div>
          </section>
        )}
      </Show>
    </div>
  );
}
