import { For, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import { connectionLabel } from "../../lib/labels.ts";
import type { CacheKeepaliveStatus, CurrentProvider, DurableEvent, QuotaBucketStatus } from "../../types.ts";
import { cacheKeepaliveText, latestCacheKeepaliveText } from "./cacheKeepalive.ts";
import type { PromptCacheState } from "./promptCache.ts";
import { formatQuotaPool, quotaWindowLabel } from "./quota.ts";

export interface QuotaProps {
  order: string[];
  buckets: Record<string, QuotaBucketStatus>;
  cacheState: PromptCacheState;
  cacheKeepalive?: CacheKeepaliveStatus | null;
  cacheEvents?: readonly DurableEvent[];
  connection: string;
  deviceId?: string;
  /** A main-session turn is running. */
  turnRunning?: boolean;
  chatGptFast?: boolean;
  /** The current provider according to usage.get; an older server does not say, then every quota is shown. */
  current?: CurrentProvider | null;
  /** Read the quota again now. Only AGY needs it; the others update as they are used. */
  onRefresh?: () => void;
  refreshing?: boolean;
}

export const CLASS_LABELS: Record<string, string> = {
  "claude-bridge": t("Claude subscription"),
  gpt: t("GPT subscription"),
  agy: "AGY",
  custom_api: t("Custom API"),
};

/** Buckets of the current provider, chosen by id only. */
export function currentBucketIds(props: QuotaProps): string[] | null {
  if (!props.current) return null;
  return props.current.quota_bucket_ids;
}

function BucketRows(props: { id: string; qb?: QuotaBucketStatus }) {
  return (
    <Show
      when={props.qb?.windows.length}
      fallback={
        <div class="kv">
          <span>{props.qb?.label ?? props.id}</span>
          <small class="muted">{props.qb ? formatQuotaPool(props.qb) : t("Not available: no quota data yet")}</small>
        </div>
      }
    >
      <For each={props.qb?.windows ?? []}>
        {(window) => (
          <div class="kv">
            <span>
              {props.qb?.label ?? props.id} · {quotaWindowLabel(window)}
            </span>
            <span class="kv-v">
              <Show
                when={typeof window.used_percent === "number" && Number.isFinite(window.used_percent)}
                fallback={<small class="muted">{t("Usage unknown")}</small>}
              >
                <span class="meter" aria-hidden="true">
                  <i style={{ width: `${Math.min(100, Math.max(0, window.used_percent!))}%` }} />
                </span>
                <b>{Math.round(window.used_percent!)}%</b>
              </Show>
              <Show when={window.reset_at_ms != null}>
                <small class="muted">{t("resets {time}", { time: formatTime(window.reset_at_ms) })}</small>
              </Show>
            </span>
          </div>
        )}
      </For>
      <Show when={props.qb?.stale && props.qb?.observed_at_ms}>
        <div class="kv">
          <small class="muted">
            {t("Updated {time}", { time: formatTime(props.qb!.observed_at_ms) })}
            {t(", may be out of date")}
          </small>
        </div>
      </Show>
    </Show>
  );
}

/** Quota details: the current provider first, all others on demand; cache, keep-alive and connection below. */
export function QuotaDetails(props: QuotaProps) {
  const ids = () => currentBucketIds(props);
  const others = () => props.order.filter((id) => !(ids() ?? []).includes(id));
  return (
    <div class="quota-details">
      <Show
        when={props.current}
        fallback={
          <>
            <div class="pop-h">{t("Quota")}</div>
            <For each={props.order}>{(id) => <BucketRows id={id} qb={props.buckets[id]} />}</For>
          </>
        }
      >
        {(cur) => (
          <>
            <div class="pop-h">
              {t("Current provider · {provider}", { provider: cur().provider_id })}
              <Show when={cur().selection_status === "provider_deleted"}>{t(" · no longer available")}</Show>
            </div>
            <Show
              when={!cur().cache_only}
              fallback={
                <div class="kv">
                  <small class="muted">
                    {t("{name} has no subscription quota, so only the cache is shown", {
                      name: CLASS_LABELS[cur().provider_class] ?? t("Custom API"),
                    })}
                  </small>
                </div>
              }
            >
              <For
                each={ids() ?? []}
                fallback={
                  <div class="kv">
                    <small class="muted">
                      {t("The quota of {name} is not known yet", {
                        name: CLASS_LABELS[cur().provider_class] ?? cur().provider_id,
                      })}
                    </small>
                  </div>
                }
              >
                {(id) => <BucketRows id={id} qb={props.buckets[id]} />}
              </For>
            </Show>
            <Show when={props.onRefresh && cur().provider_class === "agy"}>
              <div class="kv">
                <button type="button" class="btn-link" disabled={props.refreshing} onClick={() => props.onRefresh!()}>
                  {props.refreshing ? t("Reading…") : t("Refresh the quota")}
                </button>
              </div>
            </Show>
            <Show when={others().length > 0}>
              <details class="quota-all">
                <summary>{t("Show every quota")}</summary>
                <For each={others()}>{(id) => <BucketRows id={id} qb={props.buckets[id]} />}</For>
              </details>
            </Show>
          </>
        )}
      </Show>
      <div class="pop-h">{t("Cache")}</div>
      <div class="kv">
        <span>{t("Cache time left")}</span>
        <b
          class={`mono${props.cacheState.tone === "ok" ? " ok-text" : props.cacheState.tone === "warn" ? " warn-text" : " muted"}`}
        >
          {props.cacheState.detailLabel}
        </b>
      </div>
      <div class="kv">
        <span class="wrap">{cacheKeepaliveText(props.cacheKeepalive, { turnRunning: props.turnRunning })}</span>
      </div>
      <Show when={!props.turnRunning && latestCacheKeepaliveText(props.cacheEvents ?? [])}>
        {(label) => (
          <div class="kv">
            <small class="muted wrap">{label()}</small>
          </div>
        )}
      </Show>
      <div class="pop-h">{t("Connection to the server")}</div>
      <div class="kv">
        <span>{t("Server")}</span>
        <b>
          {connectionLabel(props.connection)}
          <Show when={props.deviceId}>
            {" "}
            · <span class="mono">{props.deviceId!.slice(0, 8)}</span>
          </Show>
        </b>
      </div>
    </div>
  );
}
