import { onMount, Show } from "solid-js";
import { DraftPending } from "../../../components/LoadError.tsx";
import { NumberRow, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { t } from "../../../i18n/translate.ts";
import type { createKeepaliveDraft } from "../drafts/createKeepaliveDraft.ts";

export function CacheKeepaliveCard(props: { state: ReturnType<typeof createKeepaliveDraft>; saving: boolean }) {
  const s = props.state;
  const { draft, error, busy } = s;
  const disabled = () => props.saving || busy() || !s.canSave();
  onMount(() => void s.load());
  return (
    <section class="keepalive">
      <h3 class="group-h">{t("Keep the prompt cache warm")}</h3>
      <Show when={draft()} fallback={<DraftPending state={s} />}>
        {(c) => (
          <div class="settings-group">
            <SettingsRow
              title={t("Keep warm while idle")}
              desc={t(
                "While a session is idle, tiny requests in time for the TTL keep the prompt cache alive. While a background job runs, the main session may send any number of them (0 still means off). After the job the count starts again.",
              )}
            >
              <Toggle
                label={t("Keep warm while idle")}
                checked={c().config.enabled}
                disabled={disabled()}
                onChange={(v) => s.edit({ config: { ...c().config, enabled: v } })}
              />
            </SettingsRow>
            <NumberRow
              title={t("Limit for the main session")}
              desc={t("1 by default, 0 = off")}
              min={0}
              max={10000}
              value={c().config.max_idle_keepalives}
              disabled={disabled()}
              onChange={(n) => s.edit({ config: { ...c().config, max_idle_keepalives: n } })}
            />
            <NumberRow
              title={t("Limit for each subagent")}
              desc={t("1 by default")}
              min={0}
              max={10000}
              value={c().config.subagent_max_idle_keepalives}
              disabled={disabled()}
              onChange={(n) => s.edit({ config: { ...c().config, subagent_max_idle_keepalives: n } })}
            />
            <SettingsRow
              title={t("Global keep-warm interval")}
              desc={t(
                "Empty = worked out from the TTL. At least 30 seconds, as 5m, 1h or seconds. A value that is not shorter than the TTL counts as automatic.",
              )}
            >
              <input
                class="ctx-win-input"
                aria-label={t("Global keep-warm interval")}
                type="text"
                placeholder={t("Automatic")}
                value={c().interval}
                disabled={disabled()}
                onInput={(e) => s.edit({ interval: e.currentTarget.value })}
              />
            </SettingsRow>
            <details class="advanced inner">
              <summary>{t("TTL, interval and count for single providers and models (JSON)")}</summary>
              <div class="row stack">
                <div class="row-d">
                  {t(
                    "TTL in seconds: 0 = off, 300 = 5 minutes, 3600 = 1 hour, or any other number. The value of a model counts before the one of its provider. Example: providers: {providers}, models: {models}. All fields: docs/context.md.",
                    { providers: '{"anthropic":300}', models: '{"chatgpt":{"model-id":3600}}' },
                  )}
                </div>
                <textarea
                  aria-label={t("TTL and count for single providers and models")}
                  class="code-input"
                  rows={10}
                  value={c().overrides}
                  disabled={disabled()}
                  onInput={(e) => s.edit({ overrides: e.currentTarget.value })}
                />
              </div>
            </details>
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
