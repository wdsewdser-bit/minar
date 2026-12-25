import { Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select } from "../../../components/Select.tsx";
import { NumberRow, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { count, t } from "../../../i18n/translate.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";
import { DecisionAdvanced } from "./DecisionAdvanced.tsx";
import { DecisionKeys } from "./DecisionKeys.tsx";
import { decisionNotice, prefetchAutoOffNotice, usesDecisionApi } from "./decision.ts";

/** One topic of the decision settings. */
interface TopicProps {
  settings: DecisionSettings;
  edit: DecisionDraft["edit"];
}

/** What the decision service may do. */
export function DecisionCard(props: { decision: DecisionDraft; saving: boolean }) {
  const { settings, error, loading, edit, refresh } = props.decision;
  const locked = () => props.saving || loading();
  return (
    <>
      <div class="note-box">
        {t(
          "When Gemini makes the decisions, parts of the conversation, the ledger or the code may be sent with a request. Make sure that this data may go to Google before you switch it on.",
        )}
      </div>
      <Show when={error()}>
        <LoadError message={error()} busy={locked()} onRetry={() => void refresh()} />
      </Show>
      <Show when={settings()}>
        {(current) => (
          <>
            <Notices settings={current()} edit={edit} />
            <h3 class="group-h">{t("Backend")}</h3>
            <div class="settings-group">
              <SettingsRow
                title={t("Backend for the prefetch decision")}
                desc={t("Who decides before an answer whether a prefetch is needed")}
              >
                <Select
                  ariaLabel={t("Backend for the prefetch decision")}
                  placement="bottom-end"
                  value={current().prefetch_backend}
                  onChange={(v) => edit({ prefetch_backend: v as DecisionSettings["prefetch_backend"] })}
                  options={[
                    { value: "low", label: t("Model of the low tier (default)") },
                    { value: "gemini", label: t("Gemini decision API") },
                  ]}
                />
              </SettingsRow>
            </div>
            <AutoTier settings={current()} edit={edit} />
            <AutoContinue settings={current()} edit={edit} />
            <Show when={usesDecisionApi(current())}>
              <DecisionKeys decision={props.decision} settings={current()} />
              <PrefetchMode settings={current()} edit={edit} />
            </Show>
            <DecisionAdvanced settings={current()} edit={edit} />
            <div class="section-tools">
              <button type="button" class="btn-secondary btn-sm" disabled={locked()} onClick={() => void refresh()}>
                {t("Refresh the state of the setup")}
              </button>
              <span class="muted">{t("Only reads the settings of the server, saves nothing")}</span>
            </div>
          </>
        )}
      </Show>
    </>
  );
}

function Notices(props: TopicProps) {
  return (
    <>
      <Show when={decisionNotice(props.settings)}>
        {(notice) => (
          <p class="inline-alert" role="status">
            {t(
              "{notice}. The automatic choice falls back to the saved tier, and prefetch to its normal rules. Sending works as usual.",
              { notice: notice() },
            )}
          </p>
        )}
      </Show>
      <Show when={prefetchAutoOffNotice(props.settings)}>
        {(notice) => (
          <div class="inline-alert" role="status">
            <span>{notice()}</span>{" "}
            <button
              type="button"
              class="btn-secondary btn-sm"
              onClick={() => props.edit({ prefetch_backend: "gemini" })}
            >
              {t("Switch the decision API on again")}
            </button>
          </div>
        )}
      </Show>
    </>
  );
}

const DOWNGRADE_CONFIRMATIONS = [
  { value: "0", label: t("Only up, never down") },
  ...[2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => ({
    value: String(n),
    label: count(n, "Down after {n} suggestion", "Down after {n} equal suggestions in a row"),
  })),
];

function AutoTier(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">{t("Automatic tier")}</h3>
      <div class="settings-group">
        <SettingsRow
          title={t("Automatic decisions")}
          desc={t(
            "Off by default. Counts only where a session is set to “Automatic”. After you switch it on and save, “Automatic” appears in the choice of the tier or of the effort of a session.",
          )}
        >
          <Toggle
            label={t("Automatic tier")}
            checked={props.settings.auto_tier ?? false}
            onChange={(auto_tier) => props.edit({ auto_tier })}
          />
        </SettingsRow>
        <Show when={props.settings.auto_tier}>
          <SettingsRow title={t("Automatic mode")}>
            <Select
              ariaLabel={t("Automatic mode")}
              placement="bottom-end"
              width={280}
              value={props.settings.auto_tier_mode ?? "effort"}
              onChange={(v) => props.edit({ auto_tier_mode: v as DecisionSettings["auto_tier_mode"] })}
              options={[
                { value: "effort", label: t("Only the effort of the current model (default)") },
                { value: "tier", label: t("Switch between the tiers low, med and high") },
              ]}
            />
          </SettingsRow>
          <SettingsRow
            title={t("Caution before going down")}
            desc={t(
              "With Claude and GPT subscriptions the effort of the same model can go up and down freely. Another model, or another effort on AGY and other providers, builds the cache again: there going down needs the same suggestion in two turns in a row by default. 0 means only up. Unknown models and channels without an effort of their own stay as they are. Changes happen only at the start of a turn.",
            )}
          >
            <Select
              ariaLabel={t("Caution before going down")}
              placement="bottom-end"
              width={260}
              value={String(props.settings.tier_downgrade_confirmations ?? 2)}
              onChange={(v) => props.edit({ tier_downgrade_confirmations: Number(v) })}
              options={DOWNGRADE_CONFIRMATIONS}
            />
          </SettingsRow>
        </Show>
        <SettingsRow
          title={t("Shadow mode")}
          desc={t(
            "Only records the suggestions and does not change your choice. The question goes out before the same turn.",
          )}
        >
          <Toggle
            label={t("Shadow mode")}
            checked={props.settings.auto_tier_shadow ?? false}
            onChange={(auto_tier_shadow) => props.edit({ auto_tier_shadow })}
          />
        </SettingsRow>
      </div>
    </>
  );
}

function AutoContinue(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">{t("Going on by itself")}</h3>
      <div class="settings-group">
        <SettingsRow
          title={t("Go on once after an early stop")}
          desc={t("Only when the turn stopped too early and needs nothing from you.")}
        >
          <Toggle
            label={t("Go on by itself after an early stop")}
            checked={props.settings.early_stop ?? false}
            onChange={(early_stop) => props.edit({ early_stop })}
          />
        </SettingsRow>
        <Show when={props.settings.early_stop}>
          <NumberRow
            title={t("Limit for going on")}
            desc={t("At least 0.85")}
            label={t("Probability needed for going on")}
            min={0.85}
            max={1}
            step={0.01}
            value={props.settings.early_stop_threshold ?? 0.9}
            onChange={(early_stop_threshold) => props.edit({ early_stop_threshold })}
          />
          <NumberRow
            title={t("Time limit for the decision at the end of a turn")}
            desc={t("Milliseconds")}
            min={100}
            max={8000}
            step={100}
            value={props.settings.early_stop_timeout_ms ?? 6000}
            onChange={(early_stop_timeout_ms) => props.edit({ early_stop_timeout_ms })}
          />
        </Show>
      </div>
    </>
  );
}

function PrefetchMode(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">{t("Kind of prefetch")}</h3>
      <div class="settings-group">
        <SettingsRow
          title={t("First decides whether a prefetch is needed. If so, a cheap model searches, read only.")}
          desc={t(
            "Without the decision API, prefetch goes another way that fits the settings and the task, or is left out.",
          )}
        >
          <Show
            when={(props.settings.prefetch_mode ?? "agent") !== "agent"}
            fallback={<span class="tag ok">{t("default")}</span>}
          >
            <button type="button" class="btn-secondary btn-sm" onClick={() => props.edit({ prefetch_mode: "agent" })}>
              {t("Use the default")}
            </button>
          </Show>
        </SettingsRow>
      </div>
    </>
  );
}
