import { Show } from "solid-js";
import { messageLabel } from "../../lib/labels.ts";
import { asStr } from "../../lib/text.ts";
import { StateChip, ToolRow } from "./ToolRow.tsx";
import type { ToolData } from "./toolCalls.ts";
import { firstLine } from "./toolText.ts";

/** A message of the main session, in the log of the subagent that it was for. */
export function SubagentMessageRow(props: { tool: ToolData }) {
  return (
    <div class="fold-wrap">
      <ToolRow
        tool={props.tool}
        verb="插话"
        label="主会话的插话"
        text={
          <>
            <Show when={props.tool.state !== "delivered"}>
              <StateChip tool={props.tool} text={messageLabel(String(props.tool.state))} alone={false} />
            </Show>
            <span class="s">{firstLine(props.tool.text)}</span>
          </>
        }
        time=""
      >
        <div class="fold-body">
          <Show when={asStr(props.tool.reason)}>{(reason) => <p>{reason()}</p>}</Show>
          <pre>{String(props.tool.text ?? "")}</pre>
        </div>
      </ToolRow>
    </div>
  );
}
