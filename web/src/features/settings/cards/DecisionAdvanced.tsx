import { Show } from "solid-js";
import { NumberRow, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { t } from "../../../i18n/translate.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";
import { usesDecisionApi } from "./decision.ts";

/** Thresholds and switches that few people need. */
export function DecisionAdvanced(props: { settings: DecisionSettings; edit: DecisionDraft["edit"] }) {
  return (
    <details class="advanced">
      <summary>{t("Advanced: technical values and switches for development")}</summary>
      <div class="settings-group">
        <SettingsRow
          title={t("Second stage of the cheap prefetch (development)")}
          desc={t("Looks on this computer first, shows its progress and can be skipped. Off by default.")}
        >
          <Toggle
            label={t("Second stage of the cheap prefetch")}
            checked={props.settings.prefetch_next ?? false}
            onChange={(prefetch_next) => props.edit({ prefetch_next })}
          />
        </SettingsRow>
        <Show when={props.settings.prefetch_next}>
          <SettingsRow
            title={t("Check of the net cost (development)")}
            desc={t(
              "No search subagent starts when a price is unknown, when the main model costs no more, or when nothing would be saved.",
            )}
          >
            <Toggle
              label={t("Check of the net cost of a prefetch")}
              checked={props.settings.prefetch_cost_gate ?? true}
              onChange={(prefetch_cost_gate) => props.edit({ prefetch_cost_gate })}
            />
          </SettingsRow>
        </Show>
        <NumberRow
          title={t("Confidence needed to go up")}
          min={0}
          max={1}
          step={0.01}
          value={props.settings.tier_upgrade_threshold ?? 0.6}
          onChange={(tier_upgrade_threshold) => props.edit({ tier_upgrade_threshold })}
        />
        <NumberRow
          title={t("Confidence needed to go down")}
          min={0}
          max={1}
          step={0.01}
          value={props.settings.tier_downgrade_threshold ?? 0.85}
          onChange={(tier_downgrade_threshold) => props.edit({ tier_downgrade_threshold })}
        />
        <NumberRow
          title={t("Protected turns after the low tier got stuck")}
          min={0}
          max={20}
          value={props.settings.tier_slump_protection_turns ?? 3}
          onChange={(tier_slump_protection_turns) => props.edit({ tier_slump_protection_turns })}
        />
        <NumberRow
          title={t("Turns counted for switching off by itself")}
          desc={t("Looks at the last N turns with prefetch.outcome. 0 = never switch off by itself, 50 by default.")}
          min={0}
          max={500}
          value={props.settings.prefetch_auto_off_window ?? 50}
          onChange={(prefetch_auto_off_window) => props.edit({ prefetch_auto_off_window })}
        />
        <Show when={usesDecisionApi(props.settings)}>
          <NumberRow
            title={t("Limit for a prefetch")}
            desc="prefetch_threshold"
            mono
            min={0}
            max={1}
            step={0.05}
            value={props.settings.prefetch_threshold}
            onChange={(prefetch_threshold) => props.edit({ prefetch_threshold })}
          />
          <NumberRow
            title={t("Limit for relevant files")}
            desc="relevance_threshold"
            mono
            min={0}
            max={1}
            step={0.05}
            value={props.settings.relevance_threshold}
            onChange={(relevance_threshold) => props.edit({ relevance_threshold })}
          />
          <Show when={(props.settings.prefetch_mode ?? "agent") === "agent"}>
            <NumberRow
              title={t("Time limit of the subagent")}
              desc={t("Milliseconds")}
              min={100}
              max={120000}
              step={1000}
              value={props.settings.prefetch_subagent_timeout_ms ?? 30000}
              onChange={(prefetch_subagent_timeout_ms) => props.edit({ prefetch_subagent_timeout_ms })}
            />
          </Show>
          <Show when={props.settings.prefetch_next}>
            <SettingsRow
              title={t("Prices for estimating what is saved (USD per million tokens)")}
              desc={t(
                "These are assumptions about costs that you can replace, not a bill. The key prefetch_prices takes the exact provider/model. Without a known price no subagent starts. Budget of a search: 6500 tokens written to the cache + 1000 output, minus 1000 tokens for adding the evidence. Replace the prices in config.json or with decision.set.",
              )}
              stack
            >
              <pre class="code-block">{JSON.stringify(props.settings.prefetch_prices ?? {}, null, 2)}</pre>
            </SettingsRow>
          </Show>
        </Show>
      </div>
    </details>
  );
}
