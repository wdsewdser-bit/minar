import { For, Show } from "solid-js";
import { Icon } from "../../../components/Icon.tsx";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import { t } from "../../../i18n/translate.ts";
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
        <p class="inline-alert">{t("This server cannot change the features (features.set is missing)")}</p>
      </Show>

      <SettingsCard
        title={t("Ways of working")}
        sub={t(
          "Switches the tool surface and the handling of the context in one step. After saving it counts for new sessions, and for running ones that support a hot update.",
        )}
        aside={
          <Show when={props.features.preset() === null}>
            <span class="micro-badge accent">{t("Custom mix")}</span>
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
                    <strong>{preset.name}</strong>
                    <span class="settings-preset-radio" aria-hidden="true" />
                  </div>
                  <p class="settings-preset-desc">{preset.about}</p>
                  <div class="settings-chip-row">
                    <For each={preset.highlights}>{(tag) => <span class="micro-badge">{tag}</span>}</For>
                  </div>
                </button>
              );
            }}
          </For>
        </div>

        <Show when={PRESET_META.find((p) => p.id === props.features.newPreset())}>
          {(preset) => (
            <p class="settings-hint-ok">
              {t("The preset “{name}” is chosen in the draft. “Save” at the bottom applies it.", {
                name: preset().name,
              })}
            </p>
          )}
        </Show>

        <div class="settings-card-foot">
          <span class="muted">
            {t("Do you want to set single switches, the limits for new windows, old images or keeping the cache warm?")}
          </span>
          <button type="button" class="btn-link" onClick={props.onOpenAdvanced}>
            <span>{t("Go to “Features and context”")}</span>
            <Icon name="chevron" size={14} />
          </button>
        </div>
      </SettingsCard>

      <Show when={props.systemHealth}>
        {(health) => (
          <SettingsCard
            title={t("State of the server")}
            sub={t("Free disk space, the SQLite database and whether a hot update can start.")}
            aside={
              <span class={`micro-badge${health().hotDeployReady ? " ok" : " warn"}`}>
                {health().hotDeployReady
                  ? t("Ready for a hot update")
                  : health().hotDraining
                    ? t("Hot update is coming")
                    : t("Hot update waits")}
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
                        {t("{size} free", { size: vol.freeLabel })}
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
                      {vol.totalLabel ? t("{size} in all", { size: vol.totalLabel }) : ""}
                      {vol.usedPercent !== null ? t(" · {percent}% used", { percent: vol.usedPercent }) : ""}
                    </div>
                  </div>
                )}
              </For>

              <div class="settings-metric">
                <div class="settings-metric-top">
                  <span class="settings-metric-k">{t("SQLite database")}</span>
                  <span class="mono settings-metric-v">{health().dbLabel ?? "—"}</span>
                </div>
                <div class="settings-metric-sub mono">
                  Schema {health().schemaVersion ? `v${health().schemaVersion}` : "—"}
                  <Show when={health().readPoolSize}>
                    {(all) =>
                      t(" · read pool {free}/{all}", { free: health().rpcReadSlotsAvailable ?? all(), all: all() })
                    }
                  </Show>
                </div>
              </div>

              <div class="settings-metric">
                <div class="settings-metric-top">
                  <span class="settings-metric-k">{t("At work now")}</span>
                  <span class="mono settings-metric-v">
                    {t("Turns {turns} · subagents {n}", { turns: health().activeTurns, n: health().runningSubagents })}
                  </span>
                </div>
                <div class="settings-metric-sub mono">
                  {t("Jobs {jobs} · services {services}", {
                    jobs: health().runningBackgroundJobs,
                    services: health().runningDaemons,
                  })}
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
