import { Show } from "solid-js";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { messageLabel } from "../../lib/labels.ts";
import { asStr } from "../../lib/text.ts";
import { StateChip, ToolRow } from "./ToolRow.tsx";
import { isToolFailed, type ToolData } from "./toolCalls.ts";
import { firstLine } from "./toolText.ts";

const ARRIVED = new Set<unknown>(["delivered", "completed"]);

function heading(tool: ToolData): { verb: string; label: string } {
  if (tool.name === "ask_parent") {
    const goesOn = (tool.arguments as ToolData | undefined)?.mode === "continue";
    return goesOn
      ? { verb: t("Report"), label: t("Tells the main session") }
      : { verb: t("Question"), label: t("Asks the main session and waits for the answer") };
  }
  if (tool.direction === "to_parent") return { verb: t("Report"), label: t("Report of the subagent") };
  return { verb: t("Message"), label: t("Message of the main session") };
}

/** What a subagent and its main session say to each other while the subagent works, in the log of either. */
export function SubagentMessageRow(props: { tool: ToolData }) {
  const text = () => asStr(props.tool.text) ?? asStr((props.tool.arguments as ToolData | undefined)?.text) ?? "";
  /** The log of the main session has messages of several subagents. */
  const sender = () => (props.tool.direction === "to_parent" ? asStr(props.tool.child_name) : undefined);
  const problem = () =>
    asStr(props.tool.reason) ??
    (isToolFailed(props.tool) ? (asStr(props.tool.error) ?? asStr(props.tool.output)) : undefined);
  return (
    <div class="fold-wrap">
      <ToolRow
        tool={props.tool}
        verb={heading(props.tool).verb}
        label={heading(props.tool).label}
        text={
          <>
            <Show when={!ARRIVED.has(props.tool.state)}>
              <StateChip tool={props.tool} text={messageLabel(String(props.tool.state))} alone={false} />
            </Show>
            <span class="s">{[sender(), firstLine(text())].filter(Boolean).join(t(": "))}</span>
          </>
        }
        time=""
      >
        <div class="fold-body">
          <Show when={problem()}>{(reason) => <p>{serverText(reason())}</p>}</Show>
          <pre>{text()}</pre>
        </div>
      </ToolRow>
    </div>
  );
}
