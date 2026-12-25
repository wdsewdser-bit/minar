import { Show, useContext } from "solid-js";
import { AgentAvatar } from "../../components/AgentAvatar.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { formatSubagentDuration } from "../../lib/format/time.ts";
import { DeferredOutput } from "./DeferredOutput.tsx";
import { StateChip, ToolBodyEnd, ToolRow } from "./ToolRow.tsx";
import { isToolFailed, isToolRunning, type ToolData } from "./toolCalls.ts";
import { ChildSessionOpener, SubagentLive } from "./toolContext.ts";
import { firstLine, plainLine, subagentSummary, usageLabel } from "./toolText.ts";

const LABEL = t("Subagent");

const text = (value: unknown) => (typeof value === "string" && value.trim() ? value : undefined);
const number = (value: unknown) => (typeof value === "number" ? value : undefined);

/** Why the subagent was started, what it was told, what it cost and what it answered. */
function SubagentBody(props: { tool: ToolData; onOpen?: () => void }) {
  const failed = () => isToolFailed(props.tool);
  const answer = () =>
    failed() ? (props.tool.error ?? props.tool.output) : (props.tool.output ?? props.tool.summary ?? props.tool.error);
  const cost = () => {
    const ms = number(props.tool.duration_ms);
    return [ms !== undefined && t("took {ms} ms", { ms }), usageLabel(props.tool.usage)].filter(Boolean).join(" · ");
  };
  return (
    <div class="fold-body">
      <Show when={props.onOpen}>
        <button type="button" class="btn-secondary" onClick={() => props.onOpen?.()}>
          {t("Open its session")}
        </button>
      </Show>
      <Show when={props.tool.trigger_reason || props.tool.brief}>
        <div class="subagent-section subagent-trigger">
          <strong>{t("Why it was started")}</strong>
          <Show when={props.tool.trigger_reason}>
            <p>{serverText(String(props.tool.trigger_reason))}</p>
          </Show>
          <Show when={props.tool.brief}>
            <details class="nested">
              <summary>{t("Its task")}</summary>
              <pre>{String(props.tool.brief)}</pre>
            </details>
          </Show>
        </div>
      </Show>
      <Show when={cost()}>
        <p class="subagent-meta">{cost()}</p>
      </Show>
      <DeferredOutput tool={props.tool} />
      <div class="subagent-section subagent-conclusion">
        <strong>
          {failed()
            ? t("Why it failed")
            : props.tool.state === "waiting"
              ? t("Question of the subagent")
              : t("Result of the subagent")}
        </strong>
        {/* An answer is prose; a failure is shown as it was reported. */}
        <Show
          when={!failed() && answer() != null}
          fallback={<pre>{serverText(String(answer() ?? t("Waiting for the result")))}</pre>}
        >
          <div class="subagent-prose">
            <Markdown text={String(answer())} />
          </div>
        </Show>
      </div>
      <ToolBodyEnd tool={props.tool} label={LABEL} />
    </div>
  );
}

/** A call that hands work to a subagent: who it is, what it said last, and the way into its session. */
export function SubagentCard(props: { tool: ToolData; now: number }) {
  const openChild = useContext(ChildSessionOpener);
  const live = useContext(SubagentLive);
  const child = () => live?.lookup(text(props.tool.child_id), text(props.tool.call_id));
  /** The list entry of this dispatch. A child that went on with a new task has another one: an earlier dispatch does not
   *  borrow its words or its times. */
  const dispatch = () => {
    const item = child();
    return item?.call_id === props.tool.call_id ? item : undefined;
  };
  const name = () => text(props.tool.subagent_name) ?? text(child()?.name) ?? "";
  /** The last thing it said, or else what it was told to do. */
  const latest = () => {
    const { tool } = props;
    const report = text(dispatch()?.latest_report?.text);
    const said = isToolFailed(tool)
      ? text(serverText(text(tool.error) ?? text(dispatch()?.error) ?? text(tool.output) ?? ""))
      : isToolRunning(tool)
        ? report
        : (text(tool.summary) ?? report);
    return plainLine(firstLine(said ?? text(tool.task_summary) ?? text(child()?.task_summary)));
  };
  const time = () =>
    formatSubagentDuration(
      {
        state: isToolRunning(props.tool) ? "running" : "completed",
        started_at_ms: dispatch()?.started_at_ms ?? number(props.tool.started_at_ms),
        duration_ms: number(props.tool.duration_ms) ?? dispatch()?.duration_ms,
      },
      Math.max(live?.now() ?? 0, props.now),
    );
  const summary = () => subagentSummary(props.tool);
  /** A question is open until the child goes on, which gives it a newer call in the list. */
  const answered = () => props.tool.state === "waiting" && child() !== undefined && !dispatch();
  const open = () => {
    const id = props.tool.child_session === true && text(props.tool.child_id);
    return openChild && id ? () => openChild(id) : undefined;
  };
  return (
    <div class={open() ? "fold-wrap subagent-wrap has-sa-open" : "fold-wrap subagent-wrap"}>
      <ToolRow
        tool={props.tool}
        class={["subagent-card", name() && "has-sa-name", latest() && "has-sa-latest"].filter(Boolean).join(" ")}
        verb={t("Dispatch")}
        label={LABEL}
        text={
          <>
            <span class="s">{summary()}</span>
            <StateChip tool={props.tool} text={answered() ? t("Answered") : undefined} alone={!summary()} />
          </>
        }
        extra={
          <>
            <Show when={name()}>
              <AgentAvatar name={name()} size={16} />
              <span class="sa-name" title={name()}>
                {name()}
              </span>
            </Show>
            <Show when={latest()}>
              <span class="sa-latest">{latest()}</span>
            </Show>
          </>
        }
        time={time()}
      >
        <SubagentBody tool={props.tool} onOpen={open()} />
      </ToolRow>
      <Show when={open()}>
        <button
          type="button"
          class="sa-open"
          aria-label={t("View the subagent {name}", { name: name() || String(props.tool.child_id) })}
          onClick={() => open()?.()}
        >
          {t("View")}
        </button>
      </Show>
    </div>
  );
}
