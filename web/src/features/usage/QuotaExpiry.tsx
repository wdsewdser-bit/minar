import { formatTime } from "../../lib/format/time.ts";
import type { ExpiringQuotaWindow } from "./usage.ts";

/** 额度快到期时状态行里的提示 / Status-line note shown when a quota window is about to reset. */
export function QuotaExpiry(props: { expiring: ExpiringQuotaWindow; nowMs?: number }) {
  const clock = () => formatTime(props.expiring.resetAtMs, props.nowMs);
  return (
    <span
      class="quota-expiry"
      title={`${props.expiring.bucketLabel} · ${props.expiring.windowLabel} 剩余 ${props.expiring.remainingPercent}%，将于 ${clock()} 重置`}
    >
      {props.expiring.bucketLabel} · {props.expiring.windowLabel}余 {props.expiring.remainingPercent}% · {clock()} 重置
    </span>
  );
}
