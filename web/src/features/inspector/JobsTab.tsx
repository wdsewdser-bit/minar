import { Show } from "solid-js";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { stateLabel } from "../../lib/labels.ts";
import type { DaemonRecord, JobRecord } from "../../workbenchTypes.ts";
import { isActiveJob } from "./jobs.ts";

export type DaemonAction = "start" | "stop" | "restart" | "logs";

/** Background jobs and daemons of the session. */
export function JobsTab(props: {
  ready: boolean;
  jobs: JobRecord[];
  daemons: DaemonRecord[];
  daemonLogs: { id: string; lines: string[] } | null;
  onCloseDaemonLogs: () => void;
  loading: boolean;
  error?: string;
  onRefresh: () => void;
  /** Missing when the server cannot do it. */
  onCancelJob?: (jobId: string) => void;
  onControlDaemon?: (daemon: DaemonRecord, action: DaemonAction) => void;
  busyAction: string;
}) {
  return (
    <>
      <div class="sec-head">
        <span>后台作业 & 守护进程</span>
        <button type="button" class="usage-link" disabled={props.loading || !props.ready} onClick={props.onRefresh}>
          {props.loading ? "刷新中…" : "刷新"}
        </button>
      </div>

      <Show when={props.error}>
        <p class="inline-note" role="alert">
          作业列表读取失败：{props.error}
        </p>
      </Show>
      <Show
        when={props.jobs.length > 0 || props.daemons.length > 0}
        fallback={
          <Show when={!props.error}>
            <div class="panel-card">
              <div class="muted" style={{ "font-size": "12px" }}>
                当前没有运行中或托管的后台作业与守护进程。
              </div>
            </div>
          </Show>
        }
      >
        <KeyedFor each={props.jobs} by={(job) => job.job_id}>
          {(job) => {
            const active = () => isActiveJob(job());
            return (
              <div class="panel-card">
                <div class="kv-row">
                  <span class="k" style={{ color: "var(--text)", "font-weight": 600 }}>
                    <span class={`s-dot${active() ? " run-dot dot-live" : ""}`} />
                    <span>{job().kind}</span>
                  </span>
                  <span class={`micro-badge${active() ? " accent" : job().state === "failed" ? " warn" : ""}`}>
                    {stateLabel(job().state)}
                  </span>
                </div>
                <Show when={job().command || job().summary}>
                  <div class="mono job-cmd">{job().command ?? job().summary}</div>
                </Show>
                <div class="kv-row">
                  <span class="mono muted" style={{ "font-size": "11px" }}>
                    {job().job_id.slice(0, 14)}
                  </span>
                  <Show when={active() && props.onCancelJob}>
                    <button
                      type="button"
                      class="op-link danger"
                      disabled={props.busyAction === `job:${job().job_id}`}
                      onClick={() => props.onCancelJob?.(job().job_id)}
                    >
                      停止
                    </button>
                  </Show>
                </div>
              </div>
            );
          }}
        </KeyedFor>

        <KeyedFor each={props.daemons} by={(dm) => JSON.stringify([dm.workspace_id, dm.daemon_id])}>
          {(dm) => (
            <div class="panel-card">
              <div class="kv-row">
                <span class="k" style={{ color: "var(--text)", "font-weight": 600 }}>
                  <span class={`s-dot${dm().state === "running" ? " run-dot dot-live" : ""}`} />
                  <span>daemon · {dm().daemon_id}</span>
                </span>
                <span class={`micro-badge${dm().state === "running" ? " ok" : dm().state === "failed" ? " warn" : ""}`}>
                  {stateLabel(dm().state)}
                  {dm().port ? ` :${dm().port}` : ""}
                </span>
              </div>
              <div class="mono job-cmd">{dm().cmd}</div>
              <Show when={props.onControlDaemon}>
                <div class="daemon-ops">
                  <button type="button" class="op-link" onClick={() => props.onControlDaemon?.(dm(), "logs")}>
                    日志
                  </button>
                  <button type="button" class="op-link" onClick={() => props.onControlDaemon?.(dm(), "restart")}>
                    重启
                  </button>
                  <button
                    type="button"
                    class="op-link danger"
                    onClick={() => props.onControlDaemon?.(dm(), dm().state === "running" ? "stop" : "start")}
                  >
                    {dm().state === "running" ? "停止" : "启动"}
                  </button>
                </div>
              </Show>
            </div>
          )}
        </KeyedFor>
      </Show>

      <Show when={props.daemonLogs}>
        {(logs) => (
          <div class="panel-card">
            <div class="sec-head">
              <span class="mono">日志 · {logs().id}</span>
              <button type="button" class="op-link" onClick={() => props.onCloseDaemonLogs()}>
                关闭
              </button>
            </div>
            <pre class="trace-pre mono">{logs().lines.join("\n") || "(无输出)"}</pre>
          </div>
        )}
      </Show>
    </>
  );
}
