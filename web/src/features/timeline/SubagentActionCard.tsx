import { createMemo, Show } from "solid-js";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { messageLabel, stateLabel } from "../../lib/labels.ts";
import { asStr } from "../../lib/text.ts";
import { DeferredOutput } from "./DeferredOutput.tsx";
import { StateChip, ToolBodyEnd, ToolRow } from "./ToolRow.tsx";
import { isToolFailed, type ToolData } from "./toolCalls.ts";
import { formatToolOutput, parseJson } from "./toolOutput.ts";
import { firstLine, toolTime } from "./toolText.ts";

const LABEL = t("Subagent");
const VERBS: Record<string, string> = { list: t("View"), wait: t("Wait"), send: t("Message"), stop: t("Stop") };

/** A subagent that a call is about, and what came of it. */
interface NamedChild {
  id: string;
  name: string;
  state: string;
  label: string;
  reason?: string;
  report?: string;
}

const rows = (value: unknown) => (Array.isArray(value) ? (value as ToolData[]) : []);

function namedChildren(tool: ToolData, action: string, answer: ToolData | undefined): NamedChild[] {
  const messages = rows(tool.messages);
  // A turn that was stopped gets no answer, but its message is still on the way.
  const children: ToolData[] = tool.children
    ? rows(tool.children)
    : messages.map((m) => ({ ...m, name: m.child_name }));
  return children.map((child) => {
    const same = (other: ToolData) => other.child_id === child.child_id;
    // The event of a message is newer than the answer, which does not wait for a long step.
    const message = messages.find(same);
    const state = String((message ?? child).state);
    const name = asStr(child.name) ?? asStr(child.child_id) ?? LABEL;
    const sent = action === "send";
    return {
      id: asStr(child.child_id) ?? name,
      name,
      state,
      label: sent ? messageLabel(state) : stateLabel(state),
      // The note about a message that waits, or came too late, is meant for the model.
      reason: sent && state !== "failed" ? undefined : (asStr(message?.reason) ?? asStr(child.note)),
      report: asStr(rows(answer?.items).find(same)?.report),
    };
  });
}

/** A call about subagents that are already there: it looks at them, waits for them, stops them or tells them something. */
export function SubagentActionCard(props: { tool: ToolData; action: string; now: number }) {
  const args = () => props.tool.arguments as { names?: string[]; text?: string | null };
  /** Undefined also for an answer that was cut. */
  const answer = createMemo(() =>
    typeof props.tool.output === "string" ? (parseJson(props.tool.output) as ToolData | undefined) : undefined,
  );
  const children = createMemo(() => namedChildren(props.tool, props.action, answer()));
  const summary = () => {
    const names = props.tool.children ? children().map((child) => child.name) : (args().names ?? []);
    return [names.join(t(", ")) || LABEL, firstLine(args().text)].filter(Boolean).join(" · ");
  };
  /** A message that was not read matters more than that the call went through. */
  const unread = () => (props.action === "send" ? children().find((child) => child.state !== "delivered") : undefined);
  /** The answer itself, where the lines of the subagents do not say it all: an error, a list, reports that were cut. */
  const raw = () => {
    const { error, output } = props.tool;
    if (isToolFailed(props.tool)) return asStr(error) ?? asStr(output);
    return output == null || (children().length > 0 && answer()) ? undefined : formatToolOutput(output);
  };
  return (
    <div class="fold-wrap">
      <ToolRow
        tool={props.tool}
        verb={VERBS[props.action] ?? t("Tool")}
        label={LABEL}
        text={
          <>
            <Show when={unread()} fallback={<StateChip tool={props.tool} alone={false} />}>
              {(child) => <StateChip tool={{ state: child().state }} text={child().label} alone={false} />}
            </Show>
            <span class="s">{summary()}</span>
          </>
        }
        time={toolTime(props.tool, props.now)}
      >
        <div class="fold-body">
          <Show when={asStr(args().text)}>
            {(message) => (
              <div class="subagent-section">
                <strong>{t("Text of the message")}</strong>
                <pre>{message()}</pre>
              </div>
            )}
          </Show>
          <DeferredOutput tool={props.tool} />
          <KeyedFor each={children()} by={(child) => child.id}>
            {(child) => (
              <div class="subagent-section">
                <strong>{`${child().name} · ${child().label}`}</strong>
                <Show when={child().reason}>{(reason) => <p>{serverText(reason())}</p>}</Show>
                <Show when={child().report}>
                  {(report) => (
                    <details class="nested">
                      <summary>
                        {child().state === "waiting" ? t("Question of the subagent") : t("Result of the subagent")}
                      </summary>
                      <div class="subagent-prose">
                        <Markdown text={report()} />
                      </div>
                    </details>
                  )}
                </Show>
              </div>
            )}
          </KeyedFor>
          <Show when={raw()}>{(output) => <pre>{output()}</pre>}</Show>
          <ToolBodyEnd tool={props.tool} label={LABEL} />
        </div>
      </ToolRow>
    </div>
  );
}
