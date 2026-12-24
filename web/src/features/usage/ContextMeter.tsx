import { Show } from "solid-js";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { ContextUsage, TurnUsageSummary } from "../../types.ts";
import { contextRingInfo, type SessionWindow, windowLabel } from "./contextUsage.ts";
import { formatTurnUsage } from "./turnUsage.ts";

/**
 * 上下文用量条：当前窗口用量、第几窗（换窗标记）和本次运行的用量。handoffPercent 是换窗触发点在条上的位置，
 * 后端还没给这个字段时不画；费用同理 / Context meter: usage of the current window, the window number,
 * the switch point (when the server reports it) and this run's usage. Cost is shown once the server reports it.
 */
export function ContextMeter(props: {
  usage?: ContextUsage | null;
  window?: SessionWindow;
  run?: TurnUsageSummary;
  handoffPercent?: number | null;
  costUsd?: number | null;
  onClick: () => void;
}) {
  const info = () => contextRingInfo(props.usage);
  const runText = () => {
    const r = props.run;
    if (!r) return "";
    return (
      `本次 ↑${formatTokens(r.input_tokens)} ↓${formatTokens(r.output_tokens)}` +
      (typeof props.costUsd === "number" ? ` · $${props.costUsd.toFixed(props.costUsd < 1 ? 3 : 2)}` : "")
    );
  };
  const label = () =>
    [
      props.window ? windowLabel(props.window) + "。" : "",
      info()?.label ?? "",
      typeof props.handoffPercent === "number" ? `；用到约 ${Math.round(props.handoffPercent)}% 时换窗` : "",
      props.run ? "。本次运行：" + formatTurnUsage(props.run).text : "",
      typeof props.costUsd === "number" ? `，费用约 $${props.costUsd.toFixed(3)}` : "",
    ].join("");
  return (
    <Show when={info()}>
      {(i) => (
        <button
          type="button"
          class={`ctx-ring ctx-meter tone-${i().tone}`}
          aria-label={label()}
          data-tip={label()}
          onClick={() => props.onClick()}
          onKeyDown={(e) => {
            if (e.key === "Escape") e.currentTarget.blur();
          }}
        >
          <Show when={props.window}>
            {(win) => (
              <span class="ctx-win" classList={{ "is-later": win().number > 1 }}>
                窗 {win().number}
                {win().fromStart ? "" : "+"}
              </span>
            )}
          </Show>
          <span class="ctx-bar" aria-hidden="true" classList={{ unknown: i().percent === null }}>
            <span class="ctx-bar-fill" style={{ width: `${i().percent ?? 0}%` }} />
            <Show when={typeof props.handoffPercent === "number"}>
              <span class="ctx-bar-mark" style={{ left: `${Math.min(100, Math.max(0, props.handoffPercent!))}%` }} />
            </Show>
          </span>
          <span class="ctx-pct">{i().percent !== null ? Math.round(i().percent!) + "%" : "—"}</span>
          <Show when={runText()}>
            <span class="ctx-run">{runText()}</span>
          </Show>
        </button>
      )}
    </Show>
  );
}
