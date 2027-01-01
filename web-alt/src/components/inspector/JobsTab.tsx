import { bi } from '../../theme/i18n.ts'
import { createEffect, createMemo, createSignal, For, type JSX, Show, untrack } from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import { isActiveJob, jobsFromEvents } from '../../protocol/features/inspector/jobs.ts'
import type { DaemonRecord, JobRecord } from '../../protocol/rpc/wire.ts'
import {
  Badge,
  Btn,
  EmptyNote,
  ErrorAlert,
  IconBtn,
  StatusDot,
  type StatusTone,
} from '../Primitives.tsx'
import { type DaemonAction, formatErrorText, stateLabelZh, stateTone } from './types.ts'

export interface JobsTabProps {
  readonly controller: MinarController
  readonly refreshNonce?: number
}

interface DaemonLogSnapshot {
  readonly id: string
  readonly lines: readonly string[]
  readonly truncated: boolean
}

function dotTone(state: string): StatusTone {
  const tone = stateTone(state)
  return tone === 'neutral' ? 'muted' : tone
}

export function JobsTab(props: JobsTabProps): JSX.Element {
  const [error, setError] = createSignal<string | null>(null)
  const [busyKey, setBusyKey] = createSignal<string | null>(null)
  const [daemonLogs, setDaemonLogs] = createSignal<DaemonLogSnapshot | null>(null)
  let loadGeneration = 0

  const activeSessionId = () => props.controller.store.activeSessionId()
  const isConnected = () => props.controller.store.connection().status === 'connected'

  const refresh = async (sid?: string): Promise<void> => {
    const ticket = ++loadGeneration
    setError(null)
    try {
      await props.controller.refreshJobsAndDaemons(sid ?? activeSessionId() ?? undefined)
    } catch (err) {
      if (ticket === loadGeneration) setError(formatErrorText(err))
    }
  }

  createEffect(() => {
    const sid = activeSessionId()
    setDaemonLogs(null)
    if (!isConnected()) return
    void refresh(sid ?? undefined)
  })

  let lastRefreshNonce = untrack(() => props.refreshNonce ?? 0)
  createEffect(() => {
    const nonce = props.refreshNonce ?? 0
    if (nonce <= lastRefreshNonce) return
    lastRefreshNonce = nonce
    if (isConnected()) void refresh()
  })

  const jobsList = createMemo<readonly JobRecord[]>(() => {
    const serverJobs = props.controller.jobs()
    if (serverJobs.length > 0 || isConnected()) return serverJobs
    const sid = activeSessionId()
    return sid ? jobsFromEvents(props.controller.store.session(sid).eventsVersion().list) : []
  })

  const daemonsList = createMemo<readonly DaemonRecord[]>(() => props.controller.daemons())
  const canCancelJob = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['job.cancel'],
  )
  const canControlDaemon = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['daemon.control'],
  )

  const handleCancelJob = async (jobId: string): Promise<void> => {
    const key = `job:${jobId}`
    if (busyKey() !== null) return
    setBusyKey(key)
    setError(null)
    try {
      await props.controller.cancelJob(jobId, activeSessionId() ?? undefined)
    } catch (err) {
      setError(formatErrorText(err))
    } finally {
      if (busyKey() === key) setBusyKey(null)
    }
  }

  const handleControlDaemon = async (daemon: DaemonRecord, action: DaemonAction): Promise<void> => {
    const key = `daemon:${daemon.daemon_id}:${action}`
    if (busyKey() !== null) return
    setBusyKey(key)
    setError(null)
    try {
      const res = await props.controller.controlDaemon(
        daemon.daemon_id,
        action,
        activeSessionId() ?? daemon.session_id,
      )
      if (action === 'logs') {
        setDaemonLogs({
          id: daemon.daemon_id,
          lines: Array.isArray(res.lines) ? res.lines : [],
          truncated: Boolean(res.truncated),
        })
      }
    } catch (err) {
      setError(formatErrorText(err))
    } finally {
      if (busyKey() === key) setBusyKey(null)
    }
  }

  return (
    <div class="flex h-full flex-col gap-3 overflow-y-auto px-3.5 pt-3 pb-5">
      <ErrorAlert message={error()} />

      <Show when={jobsList().length === 0 && daemonsList().length === 0 && !error()}>
        <EmptyNote label={bi("No background jobs", "暂无后台任务")} testID="jobs-empty" />
      </Show>

      <Show when={jobsList().length > 0}>
        <div class="flex flex-col">
          <For each={jobsList()}>
            {(job, idx) => (
              <div
                data-testid={`job-card-${job.job_id}`}
                class={`flex flex-col gap-1.5 py-2.5 ${idx() > 0 ? 'border-t border-line' : ''}`}
              >
                <div class="flex items-center justify-between gap-2">
                  <div class="flex min-w-0 flex-1 items-center gap-2">
                    <StatusDot tone={dotTone(job.state)} size={7} />
                    <span class="truncate text-[13px] font-medium text-title">{job.kind}</span>
                  </div>
                  <Badge label={stateLabelZh(job.state)} tone={stateTone(job.state)} />
                </div>
                <Show when={job.command ?? job.summary}>
                  {(cmd) => (
                    <div class="line-clamp-3 font-mono text-[11px] leading-[17px] text-ink select-text">
                      {cmd()}
                    </div>
                  )}
                </Show>
                <div class="flex items-center justify-between gap-2">
                  <span class="font-mono text-[11px] text-muted tabular-nums">
                    {job.job_id.slice(0, 14)}
                  </span>
                  <Show when={isActiveJob(job) && canCancelJob()}>
                    <Btn
                      iconName="stop"
                      label={busyKey() === `job:${job.job_id}` ? bi("Stopping…", "停止中…") : bi("Stop", "停止")}
                      size="sm"
                      variant="bad"
                      disabled={busyKey() !== null}
                      testID={`job-cancel-${job.job_id}`}
                      onPress={() => void handleCancelJob(job.job_id)}
                    />
                  </Show>
                </div>
              </div>
            )}
          </For>
        </div>
      </Show>

      <Show when={daemonsList().length > 0}>
        <div class="flex flex-col gap-1.5">
          <span class="text-[11px] font-medium text-muted">{bi(`Resident services ${daemonsList().length}`, `常驻服务 ${daemonsList().length}`)}</span>
          <div class="border-t border-line">
            <For each={daemonsList()}>
              {(dm, idx) => {
                const isRunning = (): boolean => dm.state === 'running'
                return (
                  <div
                    data-testid={`daemon-card-${dm.daemon_id}`}
                    class={`flex flex-col gap-1.5 py-2.5 ${idx() > 0 ? 'border-t border-line' : ''}`}
                  >
                    <div class="flex items-center justify-between gap-2">
                      <div class="flex min-w-0 flex-1 items-center gap-2">
                        <StatusDot tone={isRunning() ? 'ok' : dotTone(dm.state)} size={7} />
                        <span class="truncate font-mono text-[13px] font-medium text-title">
                          {dm.daemon_id}
                        </span>
                      </div>
                      <Badge
                        label={
                          dm.port ? `${stateLabelZh(dm.state)} :${dm.port}` : stateLabelZh(dm.state)
                        }
                        tone={isRunning() ? 'ok' : stateTone(dm.state)}
                      />
                    </div>
                    <Show when={dm.cmd}>
                      <div class="line-clamp-2 font-mono text-[11px] text-muted select-text">
                        {dm.cmd}
                      </div>
                    </Show>
                    <Show when={canControlDaemon()}>
                      <div class="flex items-center justify-end gap-1.5 pt-0.5">
                        <Btn
                          iconName="file"
                          label={bi("Logs", "日志")}
                          size="sm"
                          variant="ghost"
                          surface="paper"
                          disabled={busyKey() !== null}
                          testID={`daemon-logs-${dm.daemon_id}`}
                          onPress={() => void handleControlDaemon(dm, 'logs')}
                        />
                        <Btn
                          iconName="refresh"
                          label={bi("Restart", "重启")}
                          size="sm"
                          variant="ghost"
                          surface="paper"
                          disabled={busyKey() !== null}
                          testID={`daemon-restart-${dm.daemon_id}`}
                          onPress={() => void handleControlDaemon(dm, 'restart')}
                        />
                        <Btn
                          iconName={isRunning() ? 'stop' : undefined}
                          label={isRunning() ? bi("Stop", "停止") : bi("Start", "启动")}
                          size="sm"
                          variant={isRunning() ? 'bad' : 'default'}
                          disabled={busyKey() !== null}
                          testID={`daemon-toggle-${dm.daemon_id}`}
                          onPress={() =>
                            void handleControlDaemon(dm, isRunning() ? 'stop' : 'start')
                          }
                        />
                      </div>
                    </Show>
                  </div>
                )
              }}
            </For>
          </div>
        </div>
      </Show>

      <Show when={daemonLogs()}>
        {(logs) => (
          <div
            data-testid="daemon-logs-viewer"
            class="overflow-hidden rounded-[8px] border border-line bg-hover-paper"
          >
            <div class="flex items-center justify-between gap-2 border-b border-line px-2.5 py-1.5">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="truncate font-mono text-[12px] font-medium text-title">
                  {bi(`Logs: ${logs().id}`, `日志：${logs().id}`)}
                </span>
                <Show when={logs().truncated}>
                  <Badge label={bi("Truncated", "已截断")} tone="neutral" />
                </Show>
              </div>
              <IconBtn
                iconName="close"
                size="sm"
                surface="paper"
                tooltip={bi("Close logs", "关闭日志")}
                accessibilityLabel={bi("Close logs", "关闭日志")}
                testID="daemon-logs-close"
                onPress={() => setDaemonLogs(null)}
              />
            </div>
            <pre class="m-0 max-h-[220px] overflow-auto p-2.5 font-mono text-[11px] leading-[17px] whitespace-pre-wrap text-ink">
              {logs().lines.length > 0 ? logs().lines.join('\n') : bi("No output", "暂无输出")}
            </pre>
          </div>
        )}
      </Show>
    </div>
  )
}
