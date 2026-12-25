import { Show } from "solid-js";
import { formatElapsed } from "../../lib/format/time.ts";
import { zhOnly } from "../../lib/text.ts";
import { formatThinkingTokensHint } from "../runs/runStatus.ts";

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
              {w().activity ?? "思考中"}
              {formatThinkingTokensHint(w().activity ?? "思考中", w().thinkingTokens)}
              {w().phase ? ` · ${zhOnly(w().phase!)}` : ""}
            </span>
            <span class="run-elapsed">回合已运行 {formatElapsed(w().seconds)}</span>
            <Show when={typeof w().lastOutputSeconds === "number"}>
              <span class="t run-last">最后输出 {w().lastOutputSeconds} 秒前</span>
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
