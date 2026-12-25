import { Show } from "solid-js";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { stateLabel } from "../../lib/labels.ts";
import type { DaemonRecord, JobRecord } from "../../rpc/wire.ts";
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
        <span>{t("Background jobs and services")}</span>
        <button type="button" class="usage-link" disabled={props.loading || !props.ready} onClick={props.onRefresh}>
          {props.loading ? t("Refreshing…") : t("Refresh")}
        </button>
      </div>

      <Show when={props.error}>
        <p class="inline-note" role="alert">
          {rich("The list of jobs could not be read: {error}", { error: props.error })}
        </p>
      </Show>
      <Show
        when={props.jobs.length > 0 || props.daemons.length > 0}
        fallback={
          <Show when={!props.error}>
            <div class="panel-card">
              <div class="muted" style={{ "font-size": "12px" }}>
                {t("No background job or service is running.")}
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
                      {t("Stop")}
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
                    {t("Log")}
                  </button>
                  <button type="button" class="op-link" onClick={() => props.onControlDaemon?.(dm(), "restart")}>
                    {t("Restart")}
                  </button>
                  <button
                    type="button"
                    class="op-link danger"
                    onClick={() => props.onControlDaemon?.(dm(), dm().state === "running" ? "stop" : "start")}
                  >
                    {dm().state === "running" ? t("Stop") : t("Start")}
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
              <span class="mono">{t("Log · {id}", { id: logs().id })}</span>
              <button type="button" class="op-link" onClick={() => props.onCloseDaemonLogs()}>
                {t("Close")}
              </button>
            </div>
            <pre class="trace-pre mono">{logs().lines.join("\n") || t("(no output)")}</pre>
          </div>
        )}
      </Show>
    </>
  );
}
