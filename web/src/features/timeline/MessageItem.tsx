import { Match, Show, Switch } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { t } from "../../i18n/translate.ts";
import { copyText } from "../../lib/clipboard.ts";
import type { TimelineMessage, TurnUsageSummary } from "../../types.ts";
import { MessageAttachments } from "../attachments/MessageAttachments.tsx";
import { AssistantMessage } from "./AssistantMessage.tsx";
import type { MessageCommands } from "./commands.ts";
import { copyMessageText } from "./copyMessage.ts";
import { MessageActions } from "./MessageActions.tsx";
import { MessageOutcome, messageFailed } from "./MessageOutcome.tsx";
import { MessageTime } from "./MessageTime.tsx";
import { QueuedInput } from "./QueuedInput.tsx";
import { TurnUsageLine } from "./TurnUsageLine.tsx";

function ToolResult(props: { msg: TimelineMessage }) {
  const firstLine = () => props.msg.text.split(/\r?\n/).find((line) => line.trim()) ?? "";
  return (
    <Fold
      class="fold act tool-result"
      id={`msg:${props.msg.message_id}`}
      summary={
        <>
          <span class="act-dot is-done" aria-hidden="true" />
          <span class="chev" aria-hidden="true" />
          <span class="k">{t("Tool result")}</span> <span class="s">{firstLine()}</span>
        </>
      }
    >
      <pre class="fold-body">{props.msg.text}</pre>
    </Fold>
  );
}

export function MessageItem(props: {
  msg: TimelineMessage;
  commands: MessageCommands;
  /** The parts of the turn show the text; this only ends it. */
  footer?: boolean;
  thinkingScroll: Map<string, number>;
  /** The number of the turn that a user message starts. */
  turn?: number;
  deliveryLabel?: string;
  cancelInputId?: string;
  pinned: boolean;
  running: boolean;
  turnUsage?: TurnUsageSummary;
  turnQuota?: string[];
  onShowReceipt?: () => void;
}) {
  const m = () => props.msg;
  const isUser = () => m().role === "user";
  const copy = async () => {
    const { onFeedback, onLoadFull } = props.commands;
    if (m().contentDeferred) onFeedback(t("Reading the full text…"));
    onFeedback(
      await copyMessageText({
        deferred: () => !!m().contentDeferred,
        text: () => m().text,
        loadFull: () => onLoadFull(m()),
        write: copyText,
      }),
    );
  };
  return (
    <article
      class={`msg msg-${isUser() ? "user" : "assistant"}${messageFailed(m()) ? " is-failed" : ""}${props.footer ? " msg-footer" : ""}`}
      data-message-id={m().message_id}
    >
      <MessageOutcome msg={m()} running={props.running} commands={props.commands} />
      <Show when={isUser()}>
        <QueuedInput
          msg={m()}
          commands={props.commands}
          label={props.deliveryLabel}
          cancelInputId={props.cancelInputId}
          onCopy={() => void copy()}
        />
      </Show>
      <Switch
        fallback={
          <AssistantMessage
            msg={m()}
            footer={props.footer}
            pinned={props.pinned}
            thinkingScroll={props.thinkingScroll}
            onLoadReasoning={props.commands.onLoadReasoning}
          />
        }
      >
        <Match when={m().role === "tool"}>
          <ToolResult msg={m()} />
        </Match>
        <Match when={isUser()}>
          <div class="bubble">
            <span class="sr-only">{t("You:")}</span>
            <Markdown text={m().text} />
            <MessageAttachments items={m().attachments} delivery={m().attachmentDelivery} />
          </div>
          <MessageTime at={m().at_ms} />
        </Match>
      </Switch>
      <Show when={m().contentDeferred}>
        <button type="button" class="btn-link" onClick={() => void props.commands.onLoadFull(m())}>
          {t("Load the full text")}
        </button>
      </Show>
      <Show when={props.turnUsage || props.turnQuota || props.onShowReceipt}>
        <TurnUsageLine usage={props.turnUsage} quota={props.turnQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
      <MessageActions
        msg={m()}
        commands={props.commands}
        footer={props.footer}
        turn={props.turn}
        pinned={props.pinned}
        running={props.running}
        onCopy={() => void copy()}
      />
    </article>
  );
}
