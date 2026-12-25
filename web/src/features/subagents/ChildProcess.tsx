import { createMemo, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { count, t } from "../../i18n/translate.ts";
import { Thinking } from "../timeline/Thinking.tsx";
import { ToolActivity } from "../timeline/ToolActivity.tsx";
import { toolActivity } from "../timeline/toolCalls.ts";
import type { ChildSessionViewData } from "./childView.ts";

export function childProcessCounts(round: ChildSessionViewData) {
  const tools = toolActivity(round.toolEvents).filter((tool) => tool.name !== "subagent.message");
  return {
    count: tools.length,
    failed: tools.filter((tool) => tool.state === "failed").length,
    running: tools.filter((tool) => tool.state === "running").length,
  };
}

export function ChildProcess(props: { round: ChildSessionViewData; running: boolean; foldId: string }) {
  const counts = createMemo(() => childProcessCounts(props.round));
  const state = () => (counts().running ? "running" : counts().failed ? "failed" : "done");
  return (
    <Fold
      class={`fold act cs-process is-${state()}`}
      initial={props.running || counts().failed > 0}
      summary={
        <>
          <span class={`act-dot is-${state()}`} aria-hidden="true" />
          <span class="k">{t("Steps")}</span>
          <span class="s">
            {count(counts().count, "{n} tool call{running}", "{n} tool calls{running}", {
              running: counts().running ? t(" · running: {n}", { n: counts().running }) : "",
            })}
          </span>
          <Show when={counts().failed}>
            <span class="t group-fail-badge">{t("failed: {n}", { n: counts().failed })}</span>
          </Show>
          <span class="chev" aria-hidden="true" />
        </>
      }
    >
      <ToolActivity events={props.round.toolEvents} />
      <Show when={props.round.reasoningText || props.round.reasoningDeferred}>
        <Thinking
          reasoning={props.round.reasoningText}
          deferred={props.round.reasoningDeferred}
          model={props.round.modelLabel?.split(" · ").at(-1)}
          live={props.running}
          foldId={props.foldId}
        />
      </Show>
    </Fold>
  );
}
