import { Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";

export const messageFailed = (m: TimelineMessage) => m.status === "failed" || m.status === "uncertain";

/** What stands above a message that did not end well. */
export function MessageOutcome(props: { msg: TimelineMessage; running: boolean; commands: MessageCommands }) {
  const m = () => props.msg;
  const canRestore = () =>
    !!props.commands.onRestoreFailed &&
    !props.running &&
    m().status === "failed" &&
    m().role === "user" &&
    !m().contentDeferred &&
    !m().attachments?.length &&
    !!m().text.trim();
  return (
    <>
      <Show when={messageFailed(m())}>
        <ErrorNote
          lead={m().status === "uncertain" ? "执行结果未确认，请先核对记录，勿重复发送。" : "本轮失败："}
          message={m().failureReason ?? ""}
          label="原因"
        >
          <Show when={canRestore()}>
            <button type="button" class="btn-link" onClick={() => props.commands.onRestoreFailed?.(m())}>
              恢复到草稿后重试（不自动发送）
            </button>
          </Show>
        </ErrorNote>
      </Show>
      <Show when={m().status === "partial"}>
        <ErrorNote lead="已收到回复，但后续步骤失败：" message={m().failureReason ?? ""} label="原因" />
      </Show>
      <Show when={m().failureReason !== "quota_paused" && (m().status === "interrupted" || m().status === "cancelled")}>
        <div class="inline-note">已中断</div>
      </Show>
    </>
  );
}
