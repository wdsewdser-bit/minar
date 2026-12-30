import { onMount, Show } from "solid-js";
import { DraftPending } from "../../../components/LoadError.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { t } from "../../../i18n/translate.ts";
import type { createQuotaDraft } from "../drafts/createQuotaDraft.ts";

export function QuotaAutomationCard(props: { state: ReturnType<typeof createQuotaDraft>; saving: boolean }) {
  const s = props.state;
  const { draft: config, busy, error } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());

  return (
    <section>
      <h3 class="group-h">{t("Quota: wrap up and wake up")}</h3>
      <Show when={config()} fallback={<DraftPending state={s} />}>
        {(draft) => (
          <div class="settings-group">
            <SettingsRow
              title={t("Use the quota automation")}
              desc={t(
                "At the limit of the 5-hour quota the work is wrapped up, at the limit of the weekly quota a handover is asked for. After wrapping up or a refusal, work goes on 90 seconds after the reset. After a failure of the provider nothing wakes up.",
              )}
            >
              <Toggle
                label={t("Use the quota automation")}
                checked={draft().enabled}
                disabled={disabled()}
                onChange={(enabled) => s.edit({ enabled })}
              />
            </SettingsRow>
            <SettingsRow
              title={t("Limit for the used quota (%)")}
              desc={t("90% by default, for the 5-hour and the weekly quota alike.")}
            >
              <input
                type="number"
                min="1"
                max="100"
                step="1"
                class="num"
                aria-label={t("Limit for the used quota (%)")}
                value={draft().threshold}
                disabled={disabled()}
                onInput={(e) => s.edit({ threshold: e.currentTarget.value })}
              />
            </SettingsRow>
            <SettingsRow
              title={t("Use credits when the quota of the subscription is used up")}
              desc={t(
                "When the quota of all accounts is used up, work goes on with an account that has credits, and uses them. Work does not pause at the limit above while the account in use has credits. Once there is quota again, it switches back. Off by default.",
              )}
            >
              <Toggle
                label={t("Use credits when the quota of the subscription is used up")}
                checked={draft().creditsFallback}
                disabled={disabled()}
                onChange={(creditsFallback) => s.edit({ creditsFallback })}
              />
            </SettingsRow>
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
