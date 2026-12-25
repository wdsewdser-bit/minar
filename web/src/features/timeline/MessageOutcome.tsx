import { Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { t } from "../../i18n/translate.ts";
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
          lead={
            m().status === "uncertain"
              ? t("It is not known how this ended. Check the messages first and do not send it again. ")
              : t("The turn failed: ")
          }
          message={m().failureReason ?? ""}
          label={t("Reason")}
        >
          <Show when={canRestore()}>
            <button type="button" class="btn-link" onClick={() => props.commands.onRestoreFailed?.(m())}>
              {t("Put it back into the draft to try again (it is not sent by itself)")}
            </button>
          </Show>
        </ErrorNote>
      </Show>
      <Show when={m().status === "partial"}>
        <ErrorNote
          lead={t("The answer arrived, but a later step failed: ")}
          message={m().failureReason ?? ""}
          label={t("Reason")}
        />
      </Show>
      <Show when={m().failureReason !== "quota_paused" && (m().status === "interrupted" || m().status === "cancelled")}>
        <div class="inline-note">{t("Interrupted")}</div>
      </Show>
    </>
  );
}
