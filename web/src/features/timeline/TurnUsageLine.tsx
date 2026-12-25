import { createMemo, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { TurnUsageSummary } from "../../types.ts";
import { formatTurnUsage } from "../usage/turnUsage.ts";
import { TURN_QUOTA_HINT } from "./turnQuota.ts";

/**
 * What the assistant did in a turn: prefetch and tier cards first, then thinking, text and tools in the order
 * of seq. Older histories without stored parts fold the tools into one row.
 */
function QuotaText(props: { lines: string[] }) {
  return (
    <span title={TURN_QUOTA_HINT}>
      {props.lines.join(" · ")}
      <span class="sr-only">{t("({hint})", { hint: TURN_QUOTA_HINT })}</span>
    </span>
  );
}

export function TurnUsageLine(props: { usage?: TurnUsageSummary; quota?: string[]; onShowReceipt?: () => void }) {
  const view = () => props.usage && formatTurnUsage(props.usage);
  // Gate on presence only and read the handler at click time, so a fresh callback identity doesn't rebuild the
  // button.
  const hasReceipt = createMemo(() => !!props.onShowReceipt);
  const link = () => (
    <Show when={hasReceipt()}>
      <button type="button" class="btn-link usage-detail-link" onClick={() => props.onShowReceipt?.()}>
        {t("Usage details")}
      </button>
    </Show>
  );
  return (
    <Show
      when={view()}
      fallback={
        <Show when={(props.quota?.length ?? 0) > 0 || hasReceipt()}>
          <div class="turn-usage">
            <span class="usage-metrics">
              <QuotaText lines={props.quota ?? []} />
            </span>
            {link()}
          </div>
        </Show>
      }
    >
      {(v) => (
        <div class={`turn-usage${v().cacheInvalidated ? " is-cache-miss" : ""}`}>
          <span class="usage-metrics">
            <span>{v().inputText}</span>
            <span class="usage-sep" aria-hidden="true">
              {" "}
              ·{" "}
            </span>
            <span class={v().cacheInvalidated ? "ac-text" : "usage-hi"}>{v().cacheText}</span>
            <span class="usage-sep" aria-hidden="true">
              {" "}
              ·{" "}
            </span>
            <span>{v().outputText}</span>
            <Show when={props.quota}>
              {(lines) => (
                <>
                  <span class="usage-sep" aria-hidden="true">
                    {" "}
                    ·{" "}
                  </span>
                  <QuotaText lines={lines()} />
                </>
              )}
            </Show>
          </span>
          {link()}
        </div>
      )}
    </Show>
  );
}
