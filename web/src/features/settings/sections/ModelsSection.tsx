import { For, Show } from "solid-js";
import { Icon } from "../../../components/Icon.tsx";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select } from "../../../components/Select.tsx";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import type { FieldDrafts } from "../../../lib/fieldDrafts.ts";
import { TIER_LABELS } from "../../../lib/labels.ts";
import type { ProviderStatus } from "../../../rpc/wire.ts";
import { setUltraRoleTier } from "../../../state/features.ts";
import type { ModelListResponse, ModelPoolItem, Tier, TierBindingInfo } from "../../../types.ts";
import { ModelChoice } from "../../models/ModelChoice.tsx";
import { thinkingLabel } from "../../models/modelLabels.ts";
import type { KeepaliveDraft } from "../drafts/createKeepaliveDraft.ts";
import type { TierDraft, TierScope } from "../drafts/createTierDraft.ts";
import type { UltraDraft } from "../drafts/createUltraDraft.ts";
import { TIER_ORDER, ULTRA_ROLES } from "../featureMeta.ts";
import { ModelPool } from "../ModelPool.tsx";

export interface ModelsSectionProps {
  tiers: TierDraft;
  /** What the tiers of this machine use now: these models cannot be switched off. */
  savedTiers: TierBindingInfo[];
  ultra: UltraDraft;
  ultraLocked: boolean;
  providers: ProviderStatus[];
  pool: ModelPoolItem[];
  saving: boolean;
  onConfigureProviders: () => void;
  onRecheckProvider: (id: string) => Promise<void>;
  listModels?: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setModelEnabled?: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  keepalive: KeepaliveDraft;
  fields: FieldDrafts;
}

/** The two models of a tier: the second one takes over while the first is not available. */
function TierCard(props: ModelsSectionProps & { tier: Tier }) {
  const binding = () => props.tiers.binding(props.tier);
  const locked = () => props.tiers.locked() || props.saving;
  return (
    <section class="tier-card settings-tier-card" data-tier={props.tier}>
      <div class="tier-head">
        <h4>{TIER_LABELS[props.tier]}</h4>
      </div>
      <div class="tier-row">
        <span class="tier-k">主模型</span>
        <div class="tier-v">
          <ModelChoice
            target={binding().primary}
            providers={props.providers}
            pool={props.pool}
            disabled={locked()}
            onChange={(t) => props.tiers.edit(props.tier, "primary", t)}
            onConfigure={props.onConfigureProviders}
            onRecheck={props.onRecheckProvider}
          />
        </div>
      </div>
      <div class="tier-row">
        <span class="tier-k">备选模型</span>
        <div class="tier-v">
          <Show
            when={binding().fallback}
            fallback={
              <button
                type="button"
                class="btn-link"
                disabled={locked() || !props.providers.some((p) => p.available)}
                onClick={() => {
                  const p = props.providers.find((x) => x.available);
                  if (p) {
                    props.tiers.edit(props.tier, "fallback", {
                      provider_id: p.provider_id,
                      model_id: props.pool?.find((m) => m.provider_id === p.provider_id)?.model_id ?? p.models[0] ?? "",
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
                  disabled={locked()}
                  onChange={(t) => props.tiers.edit(props.tier, "fallback", t)}
                  onConfigure={props.onConfigureProviders}
                  onRecheck={props.onRecheckProvider}
                />
                <button
                  type="button"
                  class="btn-ghost btn-sm"
                  disabled={locked()}
                  onClick={() => props.tiers.edit(props.tier, "fallback", null)}
                >
                  清除备选
                </button>
              </>
            )}
          </Show>
        </div>
      </div>
    </section>
  );
}

export function ModelsSection(props: ModelsSectionProps) {
  return (
    <div class="settings-stack">
      <Show when={props.listModels && props.setModelEnabled}>
        <SettingsCard
          title="共享模型池"
          sub="启用或停用可用模型，并按供应商或单模型微调上下文窗口、最大输出与保活 TTL。"
        >
          <div class="settings-card-body">
            <div class="row">
              <ModelPool
                load={props.listModels!}
                setEnabled={props.setModelEnabled!}
                setProviderContextWindow={props.setProviderContextWindow}
                setModelContextWindow={props.setModelContextWindow}
                setModelMaxOutput={props.setModelMaxOutput}
                keepalive={props.keepalive}
                fields={props.fields}
                saving={props.saving}
                bound={
                  new Set(
                    props.savedTiers.flatMap((t) =>
                      [t.primary, t.fallback].filter(Boolean).map((x) => `${x!.provider_id}/${x!.model_id}`),
                    ),
                  )
                }
              />
            </div>
          </div>
        </SettingsCard>
      </Show>

      <SettingsCard
        title="四档位模型绑定"
        sub="每个档位绑定一个主模型与可选备选模型，可按本机全局或当前项目单独保存。"
        aside={
          <Select
            ariaLabel="作用范围"
            placement="bottom-end"
            value={props.tiers.scope()}
            onChange={(v) => props.tiers.setScope(v as TierScope)}
            options={[
              { value: "machine", label: "本机（所有项目）" },
              {
                value: "project",
                label: "当前项目",
                disabled: !props.tiers.canChooseProject(),
                hint: props.tiers.canChooseProject() ? undefined : "请先打开一个项目会话",
              },
            ]}
          />
        }
      >
        <Show when={props.tiers.unsupported()}>
          <p class="inline-alert">当前服务不支持修改档位（tier.set 不可用）</p>
        </Show>
        <Show when={props.tiers.scope() === "project" && props.tiers.projectState() === "loading"}>
          <p class="muted" role="status">
            正在读取项目档位…
          </p>
        </Show>
        <Show when={props.tiers.scope() === "project" && props.tiers.projectState() === "error"}>
          <LoadError message="无法读取项目档位。" onRetry={props.tiers.retryProject} />
        </Show>

        <div class="tier-grid settings-tier-grid">
          <For each={TIER_ORDER}>{(tier) => <TierCard {...props} tier={tier} />}</For>
        </div>
      </SettingsCard>

      <Show when={props.ultra.tiers()}>
        {(tiers) => (
          <SettingsCard
            title="Ultra 协作角色默认档位"
            sub="默认档位保存在本机，按上方选定范围预览生效模型。新建 Ultra 主会话或新成员未显式指定档位时使用此处配置。"
            aria-label="Ultra 角色默认档位"
          >
            <div class="settings-card-body">
              <For each={ULTRA_ROLES}>
                {([role, label]) => {
                  const target = () => props.tiers.binding(tiers()[role]).primary;
                  return (
                    <SettingsRow
                      title={label}
                      desc={
                        target().model_id
                          ? `${target().provider_id}/${target().model_id} · 默认思考：${thinkingLabel(target().default_thinking)}`
                          : "该档位未绑定模型"
                      }
                    >
                      <Select
                        ariaLabel={`${label}默认档位`}
                        value={tiers()[role]}
                        options={TIER_ORDER.map((t) => ({ value: t, label: TIER_LABELS[t] }))}
                        disabled={props.ultraLocked}
                        onChange={(t) => props.ultra.edit(setUltraRoleTier(tiers(), role, t as Tier))}
                      />
                    </SettingsRow>
                  );
                }}
              </For>
            </div>
          </SettingsCard>
        )}
      </Show>
    </div>
  );
}
