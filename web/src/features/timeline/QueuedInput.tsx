import { createSignal, Show } from "solid-js";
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
    if (withdrawal() === "not_pending") return "已开始准备或不在待发队列，未撤回";
    if (withdrawal() === "unconfirmed") return "撤回未确认，请查看此条消息的投递状态";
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
            {withdrawal() === "busy" ? "正在撤回…" : "撤回待发消息"}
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
              恢复到草稿
            </button>
          </Show>
          <button type="button" class="btn-link queue-cancel-button" onClick={() => props.onCopy()}>
            复制原文
          </button>
        </Show>
      </div>
    </Show>
  );
}
