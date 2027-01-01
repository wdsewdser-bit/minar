import { For, Show } from "solid-js";
import { Icon } from "../../../components/Icon.tsx";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select } from "../../../components/Select.tsx";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { rich, t } from "../../../i18n/translate.ts";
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
        <span class="tier-k">{t("Main model")}</span>
        <div class="tier-v">
          <ModelChoice
            target={binding().primary}
            allowPersistentTier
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
        <span class="tier-k">{t("Second model")}</span>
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
                {rich("{icon} Add a second model", { icon: <Icon name="plus" size={14} /> })}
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
                  {t("Remove the second model")}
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
          title={t("Shared model pool")}
          sub={t(
            "Switch models on and off, and set the context window, the longest output and the cache TTL for a provider or a single model.",
          )}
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
        title={t("Models of the four tiers")}
        sub={t(
          "Each tier has a main model and may have a second one, for this computer or only for the current project.",
        )}
        aside={
          <Select
            ariaLabel={t("Where it counts")}
            placement="bottom-end"
            value={props.tiers.scope()}
            onChange={(v) => props.tiers.setScope(v as TierScope)}
            options={[
              { value: "machine", label: t("This computer (all projects)") },
              {
                value: "project",
                label: t("The current project"),
                disabled: !props.tiers.canChooseProject(),
                hint: props.tiers.canChooseProject() ? undefined : t("Open a session of the project first"),
              },
            ]}
          />
        }
      >
        <Show when={props.tiers.unsupported()}>
          <p class="inline-alert">{t("This server cannot change the tiers (tier.set is missing)")}</p>
        </Show>
        <Show when={props.tiers.scope() === "project" && props.tiers.projectState() === "loading"}>
          <p class="muted" role="status">
            {t("Reading the tiers of the project…")}
          </p>
        </Show>
        <Show when={props.tiers.scope() === "project" && props.tiers.projectState() === "error"}>
          <LoadError message={t("The tiers of the project could not be read.")} onRetry={props.tiers.retryProject} />
        </Show>

        <div class="tier-grid settings-tier-grid">
          <For each={TIER_ORDER}>{(tier) => <TierCard {...props} tier={tier} />}</For>
        </div>
      </SettingsCard>

      <Show when={props.ultra.tiers()}>
        {(tiers) => (
          <SettingsCard
            title={t("Default tiers of the Ultra roles")}
            sub={t(
              "Saved on this computer. The models shown are those of the range chosen above. New Ultra sessions and new members use these tiers unless they name one.",
            )}
            aria-label={t("Ultra roles and their default tiers")}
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
                          ? t("{provider}/{model} · default effort: {effort}", {
                              provider: target().provider_id,
                              model: target().model_id,
                              effort: thinkingLabel(target().default_thinking),
                            })
                          : t("No model is set for this tier")
                      }
                    >
                      <Select
                        ariaLabel={t("Default tier: {role}", { role: label })}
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
