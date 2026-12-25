import { Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { ContextUsage, TurnUsageSummary } from "../../types.ts";
import { contextRingInfo, type SessionWindow, windowLabel } from "./contextUsage.ts";
import { formatTurnUsage } from "./turnUsage.ts";

/**
 * Context meter: usage of the current window, the window number, the switch point (when the server reports
 * it) and this run's usage. Cost is shown once the server reports it.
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
    return t("Run ↑{input} ↓{output}{cost}", {
      input: formatTokens(r.input_tokens),
      output: formatTokens(r.output_tokens),
      cost: typeof props.costUsd === "number" ? ` · $${props.costUsd.toFixed(props.costUsd < 1 ? 3 : 2)}` : "",
    });
  };
  const label = () =>
    [
      props.window ? t("{window}. ", { window: windowLabel(props.window) }) : "",
      info()?.label ?? "",
      typeof props.handoffPercent === "number"
        ? t("; a new window starts at about {percent}%", { percent: Math.round(props.handoffPercent) })
        : "",
      props.run ? t(". This run: {usage}", { usage: formatTurnUsage(props.run).text }) : "",
      typeof props.costUsd === "number" ? t(", cost about {cost}", { cost: `$${props.costUsd.toFixed(3)}` }) : "",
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
                {t("Window {number}", { number: win().number })}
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
