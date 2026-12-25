import { type JSX, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { t } from "../../i18n/translate.ts";
import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";
import { chatImagePreviewOn } from "../attachments/gallery.ts";
import { isToolFailed, isToolRunning, type ToolData } from "./toolCalls.ts";
import { firstLine, isInteractiveTool, toolStateLabel } from "./toolText.ts";
import { timelineMark } from "./toolTimeline.ts";

/** The dot of a row; "attn" waits for the user. */
function dotState(tool: ToolData) {
  const mark = timelineMark(tool);
  const over = mark === "done" || mark === "stopped";
  return over && !tool.final && isInteractiveTool(tool) ? "attn" : mark;
}

/** The pictures of a call. They stand in its row, or in its body when previews in the chat are switched off. */
function ToolImages(props: { tool: ToolData; label: string; inBody?: boolean }) {
  const name = () => [props.label, firstLine(props.tool.command_summary)].filter(Boolean).join(" · ");
  return (
    <Show when={props.inBody ? !chatImagePreviewOn() : chatImagePreviewOn()}>
      <ChatImageThumbs name={name} images={props.tool.images} grid={props.inBody} />
    </Show>
  );
}

/** The state of a call beside its short text. */
export function StateChip(props: { tool: ToolData; text?: string; alone: boolean }) {
  const state = () => String(props.tool.state ?? "running");
  return (
    <span class={"st st-" + state()} classList={{ "has-rest": !props.alone }}>
      {props.text ?? toolStateLabel(state())}
    </span>
  );
}

/** One call as a line that opens: a dot, a verb, a short text and its time. */
export function ToolRow(props: {
  tool: ToolData;
  /** Classes of this kind of card. */
  class?: string;
  verb: string;
  /** The name of the tool: the tooltip of the verb, and what its pictures are called. */
  label: string;
  /** The state and the short text, in the order of this kind of card. */
  text: JSX.Element;
  /** What this kind of card shows between the text and the time. */
  extra?: JSX.Element;
  time: string;
  /** The body, which exists only while the row is open. */
  children: JSX.Element;
}) {
  const classes = () =>
    [
      "fold act tool-card",
      props.class,
      isToolFailed(props.tool) && "is-failed",
      isToolRunning(props.tool) && "is-running",
    ]
      .filter(Boolean)
      .join(" ");
  return (
    <Fold
      class={classes()}
      id={`tool:${String(props.tool.call_id ?? "")}`}
      summary={
        <>
          <span class={"act-dot is-" + dotState(props.tool)} aria-hidden="true" />
          <span class="chev" aria-hidden="true" />
          <span class="k" title={props.label}>
            {props.verb}
          </span>{" "}
          <span class="tool-summary-copy">{props.text}</span>
          {props.extra}
          <Show when={props.time}>
            <span class="t">{props.time}</span>
          </Show>
          <ToolImages tool={props.tool} label={props.label} />
        </>
      }
    >
      {props.children}
    </Fold>
  );
}

/** What the body of a card ends with: the pictures, and a word about output that was cut. */
export function ToolBodyEnd(props: { tool: ToolData; label: string }) {
  return (
    <>
      <ToolImages tool={props.tool} label={props.label} inBody />
      <Show when={props.tool.output_truncated}>
        <p class="muted">{t("This is a summary. The full output is kept in the log of the tool")}</p>
      </Show>
    </>
  );
}
