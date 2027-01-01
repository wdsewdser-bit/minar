import { bi } from '../../theme/i18n.ts'
import { serverText } from '../../protocol/i18n/serverText.ts'
import { INSPECTOR_VIEW_LABELS, thinkingLabelFullZh } from '../../theme/copy.ts'
import type { IconName } from '../Icon.tsx'
import type { BadgeTone } from '../Primitives.tsx'

export type InspectorTab = 'diff' | 'context' | 'jobs' | 'agents' | 'ledger' | 'auto'

export interface InspectorTabDef {
  readonly id: InspectorTab
  readonly label: string
  readonly icon: IconName
}

export const INSPECTOR_TABS: readonly InspectorTabDef[] = [
  { id: 'diff', label: INSPECTOR_VIEW_LABELS.diff, icon: 'file' },
  { id: 'context', label: INSPECTOR_VIEW_LABELS.context, icon: 'cpu' },
  { id: 'jobs', label: INSPECTOR_VIEW_LABELS.jobs, icon: 'server' },
  { id: 'agents', label: INSPECTOR_VIEW_LABELS.agents, icon: 'agents' },
  { id: 'ledger', label: INSPECTOR_VIEW_LABELS.ledger, icon: 'ledger' },
  { id: 'auto', label: INSPECTOR_VIEW_LABELS.auto, icon: 'clock' },
] as const

export function isInspectorTab(value: unknown): value is InspectorTab {
  return (
    value === 'diff' ||
    value === 'context' ||
    value === 'jobs' ||
    value === 'agents' ||
    value === 'ledger' ||
    value === 'auto'
  )
}

export type DaemonAction = 'start' | 'stop' | 'restart' | 'logs'
export type LedgerNoteKind = 'constraint' | 'progress' | 'decision' | 'reasoning'
export type ScheduleKind = 'hourly' | 'interval' | 'cron' | 'manual'

export function formatCompactTokens(n: number | null | undefined): string {
  if (typeof n !== 'number' || !Number.isFinite(n) || n < 0) return '—'
  if (n >= 1_000_000) {
    return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1).replace(/\.0$/, '')}M`
  }
  if (n >= 1_000) {
    return `${(n / 1_000).toFixed(n >= 100_000 ? 0 : 1).replace(/\.0$/, '')}k`
  }
  return String(Math.round(n))
}

export function formatByteSize(bytes: number | null | undefined): string {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes < 0) return '—'
  if (bytes >= 1024 ** 4) return `${(bytes / 1024 ** 4).toFixed(1)} TB`
  if (bytes >= 1024 ** 3)
    return `${(bytes / 1024 ** 3).toFixed(bytes >= 10 * 1024 ** 3 ? 1 : 2)} GB`
  if (bytes >= 1024 ** 2)
    return `${(bytes / 1024 ** 2).toFixed(bytes >= 100 * 1024 ** 2 ? 0 : 1)} MB`
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`
  return `${Math.round(bytes)} B`
}

export function formatCountdownMs(ms: number | null | undefined): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms)) return '—'
  const sec = Math.max(0, Math.ceil(ms / 1000))
  const min = Math.floor(sec / 60)
  const rem = sec % 60
  return `${String(min).padStart(2, '0')}:${String(rem).padStart(2, '0')}`
}

export function formatDurationShort(ms: number | null | undefined): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return ''
  if (ms < 1_000) return `${Math.round(ms)}ms`
  if (ms < 60_000) {
    const secs = ms / 1_000
    return `${secs < 10 ? secs.toFixed(1) : Math.round(secs)}s`
  }
  const totalSec = Math.floor(ms / 1_000)
  const mins = Math.floor(totalSec / 60)
  if (mins < 60) {
    const remSec = totalSec % 60
    return remSec > 0 ? `${mins}m ${remSec}s` : `${mins}m`
  }
  const hours = Math.floor(mins / 60)
  const remMin = mins % 60
  return remMin > 0 ? `${hours}h ${remMin}m` : `${hours}h`
}

export function formatClockTime(ms: number | null | undefined, now: number = Date.now()): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms <= 0) return '—'
  const at = new Date(ms)
  const today = new Date(now)
  const hh = String(at.getHours()).padStart(2, '0')
  const mm = String(at.getMinutes()).padStart(2, '0')
  const time = `${hh}:${mm}`
  if (
    at.getFullYear() === today.getFullYear() &&
    at.getMonth() === today.getMonth() &&
    at.getDate() === today.getDate()
  ) {
    return time
  }
  return `${at.getMonth() + 1}/${at.getDate()} ${time}`
}

export function formatErrorText(err: unknown): string {
  if (err instanceof Error) return serverText(err.message.trim()) || bi("Action failed", "操作失败")
  return serverText(String(err).trim()) || bi("Action failed", "操作失败")
}

const STATE_LABELS: Readonly<Record<string, string>> = {
  running: bi("Running", "运行中"),
  queued: bi("Queued", "排队中"),
  pending: bi("Waiting", "等待中"),
  waiting: bi("Waiting", "等待中"),
  completed: bi("Completed", "已完成"),
  succeeded: bi("Completed", "已完成"),
  done: bi("Completed", "已完成"),
  failed: bi("Failed", "失败"),
  error: bi("Error", "异常"),
  cancelled: bi("Cancelled", "已取消"),
  canceled: bi("Cancelled", "已取消"),
  stopped: bi("Stopped", "已停止"),
  interrupted: bi("Interrupted", "已中断"),
  timed_out: bi("Timed out", "已超时"),
  timeout: bi("Timed out", "已超时"),
  pending_delivery: bi("Awaiting return", "待回传"),
  exited: bi("Exited", "已退出"),
  starting: bi("Starting", "启动中"),
}

export function stateLabelZh(state: string): string {
  return STATE_LABELS[state] ?? state
}

export function stateTone(state: string): BadgeTone {
  switch (state) {
    case 'running':
    case 'starting':
      return 'running'
    case 'completed':
    case 'succeeded':
    case 'done':
      return 'ok'
    case 'failed':
    case 'error':
    case 'timed_out':
    case 'timeout':
      return 'bad'
    case 'queued':
    case 'pending':
    case 'waiting':
    case 'pending_delivery':
    case 'interrupted':
      return 'attn'
    default:
      return 'neutral'
  }
}

export function thinkingLabelZh(level: string | null | undefined): string {
  return thinkingLabelFullZh(level)
}

export function shortModelName(model: string | null | undefined): string {
  if (!model) return ''
  const slash = model.lastIndexOf('/')
  return slash >= 0 ? model.slice(slash + 1) : model
}
