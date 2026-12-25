import { createMemo, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";
import { MessageTime } from "./MessageTime.tsx";
import { cleanRationale, firstLine } from "./toolText.ts";

const JOB_RESULTS = new Map([
  ["succeeded", "执行成功"],
  ["failed", "执行失败"],
  ["interrupted", "已中断"],
  ["cancelled", "已取消"],
  ["timed_out", "已超时"],
]);

// Trust only the envelope: raw tool output can look like a failure even on success.
function backgroundJob(m: TimelineMessage, work: string | undefined): string | undefined {
  const job = m.notification;
  if (job?.kind !== "job.bridge" || (job.job_kind !== "run_code" && job.job_kind !== "exec")) return;
  const status = JOB_RESULTS.get(job.status) ?? "有新结果";
  // The command of a script is its code, and code is no name.
  const kind = job.job_kind === "run_code" ? "脚本" : firstLine(job.command) || "命令";
  return `${cleanRationale(work) || kind} · ${status}${Number.isInteger(job.exit_code) ? " · 退出码 " + job.exit_code : ""}`;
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
        <span class="role">{job() ? "后台任务" : "系统通知"}</span>
        <MessageTime at={props.msg.at_ms} />
      </div>
      <Show when={job()} fallback={<div>{props.msg.text}</div>}>
        {(summary) => (
          <>
            <div>{summary()}</div>
            <Fold class="raw" summary="查看原始输出">
              <pre>{props.msg.text}</pre>
              <Show when={props.msg.contentDeferred}>
                <button type="button" class="btn-link" onClick={() => void props.onLoadFull(props.msg)}>
                  加载完整正文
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
