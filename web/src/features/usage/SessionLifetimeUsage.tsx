import { For, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { LifetimeTokenField, LifetimeUsage, LifetimeUsageBucket } from "../../types.ts";
import { lifetimeCostText, lifetimeCounterText } from "./lifetimeUsage.ts";

const tokenRows: Array<[LifetimeTokenField, string]> = [
  ["total_tokens", t("Total tokens")],
  ["input_uncached", t("Uncached input")],
  ["cache_read", t("Cache read tokens")],
  ["cache_write", t("Cache write tokens")],
  ["output", t("Output tokens")],
  ["reasoning", t("Reasoning tokens (included in output)")],
];

function Bucket(props: { data: LifetimeUsageBucket }) {
  return (
    <>
      <For each={tokenRows}>
        {([key, label]) => (
          <div class="kv-row">
            <span class="k">{label}</span>
            <span
              class="v mono"
              title={t("Coverage {known}/{total} records", {
                known: props.data.totals[key]?.reported_attempts ?? 0,
                total: props.data.coverage.total,
              })}
            >
              {lifetimeCounterText(props.data.totals[key], props.data.coverage.total, props.data.coverage.partial > 0)}
            </span>
          </div>
        )}
      </For>
      <div class="kv-row">
        <span class="k">{t("API-equivalent cost")}</span>
        <span
          class="v mono"
          title={t("Coverage {known}/{total} records", {
            known: props.data.cost.reported_attempts,
            total: props.data.coverage.total,
          })}
        >
          {lifetimeCostText(props.data)}
        </span>
      </div>
      <small class="muted">{t("Known amount, not the subscription debit or an invoice.")}</small>
      <div class="muted">
        {t("Cost coverage: {priced}/{total}, {estimated} estimated", {
          priced: props.data.cost.reported_attempts,
          total: props.data.coverage.total,
          estimated: props.data.cost.estimated_attempts,
        })}
      </div>
      <div class="muted">
        {t("Coverage: {total} records, {partial} partial or unknown", {
          total: props.data.coverage.total,
          partial: props.data.coverage.partial + props.data.coverage.unknown,
        })}
      </div>
      <Show
        when={
          props.data.coverage.partial > 0 ||
          props.data.totals.total_tokens.reported_attempts < props.data.coverage.total
        }
      >
        <div class="warn-text">{t("Lower bound because some receipts are missing")}</div>
      </Show>
    </>
  );
}

export function SessionLifetimeUsage(props: {
  usage?: LifetimeUsage | null;
  loading?: boolean;
  onRefresh?: () => void;
}) {
  return (
    <div class="panel-card session-lifetime-usage">
      <div class="sec-head">
        <span>{t("Session usage, including subagents")}</span>
        <Show when={props.onRefresh}>
          <button type="button" class="btn-link" disabled={props.loading} onClick={() => props.onRefresh?.()}>
            {t("Refresh session usage")}
          </button>
        </Show>
      </div>
      <Show when={props.usage} fallback={<p class="muted">{t("No lifetime usage available")}</p>}>
        {(u) => (
          <>
            <Bucket data={u()} />
            <Show when={u().by_model.length > 0}>
              <details>
                <summary>{t("By model")}</summary>
                <For each={u().by_model}>
                  {(row) => (
                    <details>
                      <summary>
                        {[row.provider_id, row.model_id].filter(Boolean).join(" / ") || t("Unknown model")}
                      </summary>
                      <Bucket data={row} />
                    </details>
                  )}
                </For>
              </details>
            </Show>
          </>
        )}
      </Show>
    </div>
  );
}
