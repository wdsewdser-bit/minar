import { createSignal, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";
import { INPUT_WITHDRAWN_LABEL, type InputWithdrawal } from "./withdrawInput.ts";

/** Whether an input reached the model, and the way to take it back while it still waits. */
export function QueuedInput(props: {
  msg: TimelineMessage;
  commands: MessageCommands;
  label?: string;
  cancelInputId?: string;
  onCopy: () => void;
}) {
  const [withdrawal, setWithdrawal] = createSignal<InputWithdrawal | "busy">();
  const settled = () => withdrawal() === "cancelled" || withdrawal() === "not_pending";
  const withdraw = async () => {
    const cancel = props.commands.onCancelInput,
      inputId = props.cancelInputId;
    if (!cancel || !inputId || withdrawal() === "busy" || settled()) return;
    setWithdrawal("busy");
    setWithdrawal(await cancel(props.msg.session_id, inputId));
  };
  const text = () => {
    if (props.label === INPUT_WITHDRAWN_LABEL || withdrawal() === "cancelled") return INPUT_WITHDRAWN_LABEL;
    if (withdrawal() === "not_pending") return t("Not withdrawn: it is being delivered or is no longer in the queue");
    if (withdrawal() === "unconfirmed")
      return t("It is not known whether it was withdrawn. See the state of this message");
    return props.label;
  };
  return (
    <Show when={text()}>
      <div class="inline-note queue-cancel-row">
        <span role="status">{text()}</span>
        <Show when={props.cancelInputId && props.commands.onCancelInput && !settled()}>
          <button
            type="button"
            class="btn-link queue-cancel-button"
            disabled={withdrawal() === "busy"}
            onClick={() => void withdraw()}
          >
            {withdrawal() === "busy" ? t("Withdrawing…") : t("Withdraw the message")}
          </button>
        </Show>
        {/* Only the device that just received the exact cancellation ACK can
            offer this shortcut; durable replay alone never populates a draft. */}
        <Show when={withdrawal() === "cancelled"}>
          <Show when={props.commands.onRestoreWithdrawn && !props.msg.contentDeferred}>
            <button
              type="button"
              class="btn-link queue-cancel-button"
              onClick={() => props.commands.onRestoreWithdrawn?.(props.msg)}
            >
              {t("Put back into the draft")}
            </button>
          </Show>
          <button type="button" class="btn-link queue-cancel-button" onClick={() => props.onCopy()}>
            {t("Copy the text")}
          </button>
        </Show>
      </div>
    </Show>
  );
}
