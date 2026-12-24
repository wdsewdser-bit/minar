import { createMemo, Show } from "solid-js";
import type { TurnUsageSummary } from "../../types.ts";
import { formatTurnUsage } from "../usage/turnUsage.ts";
import { TURN_QUOTA_HINT } from "./turnQuota.ts";

/**
 * 一轮的助手侧内容：预取/选档卡在上；有持久分块时按 seq 穿插“思考 → 文字 → 工具 → 文字”，
 * 否则（旧历史）沿用工具折叠行 / A turn's assistant side, interleaved by seq when durable parts exist.
 */
function QuotaText(props: { lines: string[] }) {
  return (
    <span title={TURN_QUOTA_HINT}>
      {props.lines.join(" · ")}
      <span class="sr-only">（{TURN_QUOTA_HINT}）</span>
    </span>
  );
}

export function TurnUsageLine(props: { usage?: TurnUsageSummary; quota?: string[]; onShowReceipt?: () => void }) {
  const view = () => props.usage && formatTurnUsage(props.usage);
  // 只按“有没有回调”决定显示；点击时再取回调，父组件每次传新函数也不重建按钮。
  // Gate on presence only and read the handler at click time, so a fresh callback identity doesn't rebuild the button.
  const hasReceipt = createMemo(() => !!props.onShowReceipt);
  const link = () => (
    <Show when={hasReceipt()}>
      <button type="button" class="btn-link usage-detail-link" onClick={() => props.onShowReceipt?.()}>
        用量明细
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
