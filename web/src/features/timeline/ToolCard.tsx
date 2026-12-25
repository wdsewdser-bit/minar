import { createMemo, Match, Show, Switch } from "solid-js";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { toolDisplayName, toolVerb } from "../../lib/toolNames.ts";
import { AutoTierLine } from "./AutoTierLine.tsx";
import { DeferredOutput } from "./DeferredOutput.tsx";
import { PrefetchCard } from "./PrefetchCard.tsx";
import { SubagentActionCard } from "./SubagentActionCard.tsx";
import { SubagentCard } from "./SubagentCard.tsx";
import { SubagentMessageRow } from "./SubagentMessageRow.tsx";
import { StateChip, ToolBodyEnd, ToolRow } from "./ToolRow.tsx";
import { childAction, isToolRunning, type ToolData } from "./toolCalls.ts";
import { formatToolDisplay, formatToolOutput } from "./toolOutput.ts";
import { cleanRationale, firstLine, RATIONALE_PREFIX, runCodeHint, toolStateLabel, toolTime } from "./toolText.ts";

/** The output of a call as it came back, or a skeleton as long as there is none. */
function ToolOutput(props: { tool: ToolData; label: string }) {
  const awaiting = () =>
    isToolRunning(props.tool) &&
    props.tool.display == null &&
    props.tool.output == null &&
    props.tool.error == null &&
    !props.tool.replayContent;
  const kind = () => (props.tool.display as ToolData | undefined)?.kind;
  const output = () =>
    formatToolDisplay(props.tool.display, props.label) ??
    (props.tool.output != null
      ? formatToolOutput(props.tool.output, props.label)
      : serverText(String(props.tool.error ?? t("Waiting for the result of the tool"))));
  return (
    <Show
      when={awaiting()}
      fallback={<pre data-tool-kind={typeof kind() === "string" ? String(kind()) : undefined}>{output()}</pre>}
    >
      <div class="act-skeleton" role="status" aria-label={t("Waiting for the result of the tool")}>
        <i />
        <i />
        <i />
      </div>
    </Show>
  );
}

function PlainToolCard(props: { tool: ToolData; now: number }) {
  const label = () => toolDisplayName(String(props.tool.name ?? t("Tool")));
  const running = () => isToolRunning(props.tool);
  const hint = createMemo(() => runCodeHint(props.tool));
  const state = () =>
    props.tool.background === true && running()
      ? t("Running in the background")
      : (hint() ? t("Script") : "") + toolStateLabel(props.tool.state);
  // The row starts with a verb. The name of the tool stands in when there is nothing else to say.
  const summary = createMemo(
    () =>
      [hint(), running() && firstLine(props.tool.command_summary), cleanRationale(props.tool.rationale)]
        .filter(Boolean)
        .join(" · ") || label(),
  );
  const rationale = () =>
    String(props.tool.rationale ?? "")
      .trim()
      .replace(RATIONALE_PREFIX, "");
  return (
    <div class="fold-wrap">
      <ToolRow
        tool={props.tool}
        verb={toolVerb(String(props.tool.name ?? ""))}
        label={label()}
        text={
          <>
            <StateChip tool={props.tool} text={state()} alone={!summary()} />
            <span class="s">{summary()}</span>
          </>
        }
        time={toolTime(props.tool, props.now)}
      >
        <div class="fold-body">
          <Show when={rationale() && rationale() !== cleanRationale(props.tool.rationale)}>
            <p>{rationale()}</p>
          </Show>
          <DeferredOutput tool={props.tool} />
          <ToolOutput tool={props.tool} label={label()} />
          <ToolBodyEnd tool={props.tool} label={label()} />
        </div>
      </ToolRow>
    </div>
  );
}

/** A tool call, a prefetch or an automatic choice in the timeline. */
export function ToolCard(props: {
  tool: ToolData;
  now: number;
  onSkipPrefetch?: (callId: string) => Promise<unknown>;
}) {
  return (
    <Switch fallback={<PlainToolCard tool={props.tool} now={props.now} />}>
      <Match when={props.tool.name === "tier"}>
        <AutoTierLine tool={props.tool} />
      </Match>
      <Match when={childAction(props.tool)}>
        {(action) => <SubagentActionCard tool={props.tool} action={action()} now={props.now} />}
      </Match>
      <Match when={props.tool.name === "subagent.message" || props.tool.name === "ask_parent"}>
        <SubagentMessageRow tool={props.tool} />
      </Match>
      <Match when={props.tool.name === "subagent"}>
        <SubagentCard tool={props.tool} now={props.now} />
      </Match>
      <Match when={props.tool.name === "prefetch"}>
        <PrefetchCard tool={props.tool} now={props.now} onSkip={props.onSkipPrefetch} />
      </Match>
    </Switch>
  );
}
