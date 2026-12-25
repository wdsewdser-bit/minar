import { Show } from "solid-js";
import { serverText } from "../../i18n/serverText.ts";
import { rich, t } from "../../i18n/translate.ts";
import { formatElapsed } from "../../lib/format/time.ts";
import { formatThinkingTokensHint, THINKING } from "../runs/runStatus.ts";

export interface RunWait {
  seconds: number;
  phase: string | null;
  activity?: string;
  thinkingTokens?: number | null;
  lastOutputSeconds?: number | null;
}

/** The line below the last turn: what the running turn does, or what still runs in the background after it. */
export function RunStatus(props: { waiting: RunWait | null; idleNote?: string | null }) {
  return (
    <>
      <Show when={props.waiting}>
        {(w) => (
          <div class="run-status">
            <span class="act-dot is-running" aria-hidden="true" />
            <span role="status" class="run-activity">
              {w().activity ?? THINKING}
              {formatThinkingTokensHint(w().activity ?? THINKING, w().thinkingTokens)}
              {w().phase ? ` · ${serverText(w().phase!)}` : ""}
            </span>
            <span class="run-elapsed">
              {t("The turn has been running for {time}", { time: formatElapsed(w().seconds) })}
            </span>
            <Show when={typeof w().lastOutputSeconds === "number"}>
              <span class="t run-last">{rich("last output {seconds} s ago", { seconds: w().lastOutputSeconds })}</span>
            </Show>
          </div>
        )}
      </Show>
      <Show when={!props.waiting && props.idleNote}>
        <div class="run-status run-idle" role="status">
          <span class="run-activity">{props.idleNote}</span>
        </div>
      </Show>
    </>
  );
}
