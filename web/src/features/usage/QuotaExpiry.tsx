import { t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { ExpiringQuotaWindow } from "./quota.ts";

/** Status-line note shown when a quota window is about to reset. */
export function QuotaExpiry(props: { expiring: ExpiringQuotaWindow; nowMs?: number }) {
  const clock = () => formatTime(props.expiring.resetAtMs, props.nowMs);
  return (
    <span
      class="quota-expiry"
      title={t("{label} · {window}: {percent}% left, resets {time}", {
        label: props.expiring.bucketLabel,
        window: props.expiring.windowLabel,
        percent: props.expiring.remainingPercent,
        time: clock(),
      })}
    >
      {t("{label} · {window}: {percent}% left · resets {time}", {
        label: props.expiring.bucketLabel,
        window: props.expiring.windowLabel,
        percent: props.expiring.remainingPercent,
        time: clock(),
      })}
    </span>
  );
}
