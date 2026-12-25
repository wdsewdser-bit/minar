import { createMemo, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";
import { MessageTime } from "./MessageTime.tsx";
import { cleanRationale, firstLine } from "./toolText.ts";

const JOB_RESULTS = new Map([
  ["succeeded", t("Succeeded")],
  ["failed", t("Ended with an error")],
  ["interrupted", t("Interrupted")],
  ["cancelled", t("Cancelled")],
  ["timed_out", t("Timed out")],
]);

// Trust only the envelope: raw tool output can look like a failure even on success.
function backgroundJob(m: TimelineMessage, work: string | undefined): string | undefined {
  const job = m.notification;
  if (job?.kind !== "job.bridge" || (job.job_kind !== "run_code" && job.job_kind !== "exec")) return;
  const status = JOB_RESULTS.get(job.status) ?? t("New result");
  // The command of a script is its code, and code is no name.
  const kind = job.job_kind === "run_code" ? t("Script") : firstLine(job.command) || t("Command");
  const exit = Number.isInteger(job.exit_code) ? t(" · exit code {code}", { code: job.exit_code! }) : "";
  return `${cleanRationale(work) || kind} · ${status}${exit}`;
}

function noticeText(m: TimelineMessage): string {
  const each = m.notification?.jobs?.map((job) => job.summary);
  return each?.every((text) => text !== undefined) ? each.map(serverText).join(" · ") : serverText(m.text);
}

/** What the server told the model: the end of a background job, or another notice. */
export function NotificationItem(props: {
  msg: TimelineMessage;
  /** What the job worked on, when its call said so. */
  work?: string;
  deliveryLabel?: string;
  onLoadFull: MessageCommands["onLoadFull"];
}) {
  const job = createMemo(() => backgroundJob(props.msg, props.work));
  return (
    <article class="msg job-notification" data-message-id={props.msg.message_id}>
      <div class="msg-meta">
        <span class="role">{job() ? t("Background job") : t("System notice")}</span>
        <MessageTime at={props.msg.at_ms} />
      </div>
      <Show when={job()} fallback={<div>{noticeText(props.msg)}</div>}>
        {(summary) => (
          <>
            <div>{summary()}</div>
            <Fold class="raw" summary={t("Raw output")}>
              <pre>{props.msg.text}</pre>
              <Show when={props.msg.contentDeferred}>
                <button type="button" class="btn-link" onClick={() => void props.onLoadFull(props.msg)}>
                  {t("Load the full text")}
                </button>
              </Show>
            </Fold>
          </>
        )}
      </Show>
      <Show when={props.deliveryLabel}>
        <div class="inline-note" role="status">
          {props.deliveryLabel}
        </div>
      </Show>
    </article>
  );
}
