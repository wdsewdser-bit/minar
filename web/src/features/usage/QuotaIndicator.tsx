import { Show } from "solid-js";
import { Popover } from "../../components/Popover.tsx";
import { StatusDot } from "../../components/StatusDot.tsx";
import { t } from "../../i18n/translate.ts";
import { connectionLabel } from "../../lib/labels.ts";
import { CLASS_LABELS, currentBucketIds, QuotaDetails, type QuotaProps } from "./QuotaDetails.tsx";
import { worstQuotaPercent } from "./quota.ts";

/**
 * The quota bar at the foot of the sidebar: only the current provider (for a custom API only the cache); a
 * click opens the details.
 */
export function QuotaIndicator(props: QuotaProps) {
  const ids = () => currentBucketIds(props);
  const worst = () => worstQuotaPercent((ids() ?? props.order).map((id) => props.buckets[id]));
  const showQuota = () => !props.current?.cache_only;
  const label = () => {
    const cur = props.current;
    if (!cur) return t("Quota");
    const first = cur.quota_bucket_ids.map((id) => props.buckets[id]?.label).find(Boolean);
    return first ?? CLASS_LABELS[cur.provider_class] ?? t("Quota");
  };
  const percent = () => (worst() === null ? "—" : `${Math.round(worst()!)}%`);
  const inWords = () =>
    [
      connectionLabel(props.connection),
      showQuota() && `${label()} ${percent()}`,
      t("Cache {state}", { state: props.cacheState.shortLabel }),
    ]
      .filter(Boolean)
      .join(" · ");
  return (
    <Popover
      ariaLabel={t("Details of the quota, the cache and the connection")}
      value={inWords()}
      title={t("Quota, cache and connection")}
      triggerClass="quota-pill"
      placement="top-start"
      width={320}
      label={
        <>
          <StatusDot class={`status-dot status-${props.connection}`} />
          <Show when={showQuota()}>
            <span>{label()}</span>
            <Show when={props.current?.provider_id === "chatgpt" && props.chatGptFast}>
              <small>Fast</small>
            </Show>
            <span class="meter" aria-hidden="true">
              <i style={{ width: `${worst() ?? 0}%` }} />
            </span>
            <span class="mono">{percent()}</span>
            <span class="sep" aria-hidden="true" />
          </Show>
          <span>{t("Cache")}</span>
          <span class="mono">{props.cacheState.shortLabel}</span>
        </>
      }
    >
      {() => <QuotaDetails {...props} />}
    </Popover>
  );
}
