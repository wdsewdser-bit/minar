/**
 * Pure, DOM-free telemetry projection for Minar's composer-docked Statusline HUD.
 * Derives every metric strictly from real Minar backend snapshots (`UsageResult`,
 * `ContextUsage`, `QuotaBucketStatus`, `SessionMeta`, `SystemHealthResponse`) —
 * never fabricates cost or speed figures absent from the wire protocol.
 */
import type { SystemHealthResponse } from '../protocol/rpc/wire.ts'
import { effectiveHandoffPercent } from '../protocol/state/features.ts'
import type {
  ContextUsage,
  DurableEvent,
  HarnessFeatures,
  QuotaBucketStatus,
  SubagentItem,
  ThinkingLevel,
  TierBindingInfo,
  TurnUsageSummary,
  UsageResult,
} from '../protocol/types.ts'
import { contextSourceLabelZh, TELEMETRY_COPY, THINKING_LABELS_SHORT } from '../theme/copy.ts'
import { bi } from '../theme/i18n.ts'
import type { CacheTtlState, SessionMeta } from './store.ts'

export type TelemetryTone = 'accent' | 'ok' | 'running' | 'attn' | 'bad' | 'muted'

export interface StatuslineContextMetric {
  readonly percent: number
  readonly usedTokens: number | null
  readonly windowTokens: number
  readonly windowNumber: number | null
  readonly usedLabel: string
  readonly compactReadout: string
  readonly tone: TelemetryTone
  readonly urgePercent: number
  readonly forcePercent: number
  readonly sourceLabel: string
}

export interface StatuslineCacheMetric {
  readonly status: 'active' | 'warm' | 'expired' | 'none'
  readonly statusLabel: string
  readonly tone: TelemetryTone
  readonly hitRatePercent: number | null
  readonly remainingLabel: string | null
  readonly expiresAtMs: number | null
  readonly shouldTick: boolean
  readonly visible: boolean
}

export interface StatuslineTokensMetric {
  readonly inputTokens: number
  readonly outputTokens: number
  readonly cacheReadTokens: number
  readonly cacheWriteTokens: number
  readonly inputCompact: string
  readonly outputCompact: string
  readonly compactLabel: string
}

export interface StatuslineQuotaWindow {
  readonly id: 'five_hour' | 'weekly'
  readonly shortLabel: string
  readonly usedPercent: number
  readonly resetLabel: string | null
  readonly tone: TelemetryTone
}

export interface StatuslineSubagentSummary {
  readonly id: string
  readonly label: string
  readonly model: string | null
  readonly running: boolean
  readonly failed: boolean
  readonly statusLabel: string
}

export interface StatuslineSnapshot {
  readonly context: StatuslineContextMetric
  readonly cache: StatuslineCacheMetric
  readonly tokens: StatuslineTokensMetric | null
  readonly quotas: readonly StatuslineQuotaWindow[]
  readonly subagentCount: number
  readonly subagents: readonly StatuslineSubagentSummary[]
  readonly running: boolean
  readonly modelShort: string | null
  readonly effortLabel: string | null
  readonly healthWarning: string | null
}

const DEFAULT_TTL_SECS = 300

function positiveFinite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : null
}

function finiteNum(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

export function formatCompactNumber(count: number): string {
  if (!Number.isFinite(count) || count < 0) return '0'
  if (count < 1000) return String(Math.round(count))
  if (count < 100_000) return `${(count / 1000).toFixed(1)}k`
  if (count < 1_000_000) return `${Math.round(count / 1000)}k`
  return `${(count / 1_000_000).toFixed(2)}M`
}

export function formatCountdownShort(ms: number): string {
  const secs = Math.max(0, Math.floor(ms / 1000))
  const mins = Math.floor(secs / 60)
  const rem = secs % 60
  return `${String(mins).padStart(2, '0')}:${String(rem).padStart(2, '0')}`
}

export function formatResetCountdown(
  resetAtMs: number | null | undefined,
  nowMs: number,
): string | null {
  if (typeof resetAtMs !== 'number' || !Number.isFinite(resetAtMs)) return null
  const deltaMs = resetAtMs - nowMs
  if (deltaMs <= 0) return bi("Resetting soon", "即将重置")
  const totalMins = Math.ceil(deltaMs / 60_000)
  if (totalMins < 60) return `${totalMins}m`
  const hours = Math.floor(totalMins / 60)
  const mins = totalMins % 60
  if (hours < 24) return mins > 0 ? `${hours}h${mins}m` : `${hours}h`
  const days = Math.floor(hours / 24)
  const remH = hours % 24
  return remH > 0 ? `${days}d${remH}h` : `${days}d`
}

function shortModelLabel(raw: string | null | undefined): string | null {
  if (!raw) return null
  const slash = raw.lastIndexOf('/')
  const name = slash >= 0 ? raw.slice(slash + 1) : raw
  return name.trim() || null
}

function resolveContextPercent(
  usage: ContextUsage | null,
  usedTokens: number | null,
  windowTokens: number,
): number {
  if (typeof usage?.used_percent === 'number' && Number.isFinite(usage.used_percent)) {
    return Math.min(100, Math.max(0, Math.round(usage.used_percent)))
  }
  if (usedTokens !== null && windowTokens > 0) {
    return Math.min(100, Math.max(0, Math.round((usedTokens / windowTokens) * 100)))
  }
  return 0
}

/** A bounded replay can omit the first window. Read the absolute epoch ID,
 * not the number of activations that happen to be visible. */
export function latestContextEpoch(events: readonly DurableEvent[]): number | null {
  for (let i = events.length - 1; i >= 0; --i) {
    const event = events[i]
    if (event.type === 'context.activated') {
      const epoch = /^epoch-(\d+)$/.exec(String(event.data?.epoch_id ?? ''))
      const number = Number(epoch?.[1])
      if (Number.isSafeInteger(number) && number > 0) return number
    }
    if (event.type === 'session.created') return 1
  }
  return null
}

function deriveContextMetric(
  usage: ContextUsage | null,
  windowNumber: number | null,
  globalWindow: number,
  features: HarnessFeatures,
  isClaudeProvider: boolean,
): StatuslineContextMetric {
  const usedTokens = typeof usage?.context_tokens === 'number' ? usage.context_tokens : null
  const windowTokens = positiveFinite(usage?.context_window) ?? globalWindow
  const percent = resolveContextPercent(usage, usedTokens, windowTokens)
  const { urge, force } = effectiveHandoffPercent(
    features.handoff_soft_remind_percent ?? null,
    features.handoff_force_percent ?? null,
    isClaudeProvider,
  )
  const tone: TelemetryTone =
    percent >= force || percent >= 85 ? 'bad' : percent >= urge || percent >= 65 ? 'attn' : 'accent'
  const usedLabel = usedTokens !== null ? formatCompactNumber(usedTokens) : '0'
  const compactReadout =
    windowTokens > 0 ? `${usedLabel} / ${formatCompactNumber(windowTokens)}` : '—'

  return {
    percent,
    usedTokens,
    windowTokens,
    windowNumber,
    usedLabel,
    compactReadout,
    tone,
    urgePercent: urge,
    forcePercent: force,
    sourceLabel: contextSourceLabelZh(usage?.source),
  }
}

function computeCacheRemainingMs(
  snap: Partial<UsageResult> | null,
  storeCache: CacheTtlState,
  contextObservedAtMs: number | undefined,
  nowMs: number,
): { readonly remainingMs: number | null; readonly noTtl: boolean; readonly known: boolean } {
  const keepalive = snap?.cache_keepalive ?? null
  const noTtl = [snap?.cache_ttl_ms, keepalive?.ttl_ms, keepalive?.ttl_secs].some(
    (v) => typeof v === 'number' && v <= 0,
  )
  const serverTtlMs = positiveFinite(snap?.cache_ttl_ms) ?? positiveFinite(keepalive?.ttl_ms)
  const ttlSecs =
    positiveFinite(keepalive?.ttl_secs) ??
    (serverTtlMs !== null ? Math.round(serverTtlMs / 1000) : DEFAULT_TTL_SECS)
  const baseMs = Math.min(positiveFinite(storeCache.observedAtMs) ?? nowMs, nowMs)
  const latestActivity = Math.max(
    positiveFinite(snap?.cache_last_activity_ms ?? keepalive?.last_activity_ms) ?? 0,
    positiveFinite(contextObservedAtMs) ?? 0,
  )

  const explicitExpiries = [
    finiteNum(snap?.cache_expires_at_ms),
    finiteNum(keepalive?.expires_at_ms),
  ].filter((v): v is number => v !== null)

  const fallbackExpiries = [
    !noTtl && latestActivity > 0 ? latestActivity + ttlSecs * 1000 : null,
    ...[snap?.cache_ttl_remaining_ms, keepalive?.remaining_ms, storeCache.remainingMs].map(
      (rem) => {
        const val = finiteNum(rem)
        return val !== null ? baseMs + val : null
      },
    ),
  ].filter((v): v is number => v !== null)

  const candidates = explicitExpiries.length > 0 ? explicitExpiries : fallbackExpiries

  const isUnknown = snap?.cache_status === 'unknown' || keepalive?.cache_status === 'unknown'
  const known = !noTtl && !isUnknown
  const rawLeft = candidates.length > 0 ? Math.max(0, Math.max(...candidates) - nowMs) : null
  return { remainingMs: rawLeft === 0 && !known ? null : rawLeft, noTtl, known }
}

function deriveCacheMetric(
  snap: Partial<UsageResult> | null,
  storeCache: CacheTtlState,
  contextObservedAtMs: number | undefined,
  running: boolean,
  usageSummary: TurnUsageSummary | null,
  nowMs: number,
): StatuslineCacheMetric {
  const keepalive = snap?.cache_keepalive ?? null
  const { remainingMs, noTtl, known } = computeCacheRemainingMs(
    snap,
    storeCache,
    contextObservedAtMs,
    nowMs,
  )
  const hitRatePercent =
    usageSummary && (usageSummary.input_tokens > 0 || usageSummary.cache_read_tokens > 0)
      ? Math.round(Math.max(0, Math.min(1, usageSummary.cache_hit_rate)) * 100)
      : null

  // Run state belongs to the selected session, not an earlier usage receipt.
  // Old active_turn/turn_running receipts may outlive the terminal event.
  const isActiveTurn = running

  if (isActiveTurn) {
    const activeLeft = Boolean(remainingMs && remainingMs > 0)
    return {
      status: 'active',
      statusLabel: TELEMETRY_COPY.cacheActive,
      tone: 'running',
      hitRatePercent,
      remainingLabel: activeLeft && remainingMs ? formatCountdownShort(remainingMs) : null,
      expiresAtMs: activeLeft && remainingMs ? nowMs + remainingMs : null,
      shouldTick: activeLeft,
      visible: true,
    }
  }
  if (remainingMs !== null && remainingMs > 0) {
    return {
      status: 'warm',
      statusLabel: TELEMETRY_COPY.cacheWarm,
      tone: 'ok',
      hitRatePercent,
      remainingLabel: formatCountdownShort(remainingMs),
      expiresAtMs: nowMs + remainingMs,
      shouldTick: true,
      visible: true,
    }
  }
  const isExpired =
    remainingMs === 0 || snap?.cache_status === 'expired' || keepalive?.cache_status === 'expired'
  if (known && isExpired) {
    return {
      status: 'expired',
      statusLabel: TELEMETRY_COPY.cacheExpired,
      tone: 'attn',
      hitRatePercent,
      remainingLabel: null,
      expiresAtMs: null,
      shouldTick: false,
      visible: true,
    }
  }
  return {
    status: 'none',
    statusLabel: noTtl ? bi("No TTL", "无 TTL") : TELEMETRY_COPY.cacheNone,
    tone: 'muted',
    hitRatePercent,
    remainingLabel: null,
    expiresAtMs: null,
    shouldTick: false,
    visible: hitRatePercent !== null,
  }
}

function deriveTokensMetric(summary: TurnUsageSummary | null): StatuslineTokensMetric | null {
  if (!summary) return null
  if (summary.input_tokens <= 0 && summary.output_tokens <= 0) return null
  const inputCompact = formatCompactNumber(summary.input_tokens)
  const outputCompact = formatCompactNumber(summary.output_tokens)
  const cacheWriteTokens =
    typeof summary.cache_write_tokens === 'number' && summary.cache_write_tokens > 0
      ? summary.cache_write_tokens
      : 0
  return {
    inputTokens: summary.input_tokens,
    outputTokens: summary.output_tokens,
    cacheReadTokens: summary.cache_read_tokens,
    cacheWriteTokens,
    inputCompact,
    outputCompact,
    compactLabel: `↑${inputCompact} ↓${outputCompact}`,
  }
}

function quotaTone(usedPercent: number): TelemetryTone {
  if (usedPercent >= 90) return 'bad'
  if (usedPercent >= 75) return 'attn'
  return 'accent'
}

function pickPrimaryQuotaBucket(
  buckets: readonly QuotaBucketStatus[],
  preferredIds: readonly string[],
  providerId: string | undefined,
): QuotaBucketStatus | null {
  if (buckets.length === 0) return null
  for (const id of preferredIds) {
    const match = buckets.find(
      (b) =>
        b.quota_bucket_id === id &&
        (typeof b.five_hour?.used_percent === 'number' ||
          typeof b.weekly?.used_percent === 'number'),
    )
    if (match) return match
  }
  // Avoid showing another account's quota while a session is loading or
  // when its selected provider does not expose a known bucket.
  if (preferredIds.length > 0 || !providerId) return null
  const matching = buckets.filter(b => b.provider_id === providerId)
  return matching.length === 1 ? matching[0] : null
}

function deriveQuotaWindows(
  buckets: readonly QuotaBucketStatus[],
  preferredIds: readonly string[],
  providerId: string | undefined,
  nowMs: number,
): readonly StatuslineQuotaWindow[] {
  const bucket = pickPrimaryQuotaBucket(buckets, preferredIds, providerId)
  if (!bucket) return []
  const out: StatuslineQuotaWindow[] = []
  if (typeof bucket.five_hour?.used_percent === 'number') {
    const used = Math.min(100, Math.max(0, Math.round(bucket.five_hour.used_percent)))
    out.push({
      id: 'five_hour',
      shortLabel: '5h',
      usedPercent: used,
      resetLabel: formatResetCountdown(bucket.five_hour.reset_at_ms, nowMs),
      tone: quotaTone(used),
    })
  }
  if (typeof bucket.weekly?.used_percent === 'number') {
    const used = Math.min(100, Math.max(0, Math.round(bucket.weekly.used_percent)))
    out.push({
      id: 'weekly',
      shortLabel: bi("Week", "周"),
      usedPercent: used,
      resetLabel: formatResetCountdown(bucket.weekly.reset_at_ms, nowMs),
      tone: quotaTone(used),
    })
  }
  return out
}

function resolveHealthWarning(health: SystemHealthResponse | null): string | null {
  if (!health) return null
  if (health.hot_draining) return bi("Hot switching", "热切换中")
  if (health.disks?.fail_closed) return bi("Disk full", "磁盘已满")
  if (health.disks?.warning_below_threshold) return bi("Low disk space", "磁盘偏低")
  return null
}

export interface DeriveStatuslineInput {
  readonly meta: SessionMeta | null
  readonly liveContextUsage: ContextUsage | undefined
  readonly activationEpoch?: number | null
  readonly usageSnapshot: Partial<UsageResult> | null
  readonly cacheTtl: CacheTtlState
  readonly quotaBuckets: readonly QuotaBucketStatus[]
  readonly subagents?: readonly SubagentItem[]
  readonly features: HarnessFeatures
  readonly tiers: readonly TierBindingInfo[]
  readonly globalContextWindow: number
  readonly systemHealth: SystemHealthResponse | null
  readonly isClaudeProvider: boolean
  readonly nowMs: number
}

function resolveEffortLabel(
  thinking: ThinkingLevel | undefined,
  tierDefault: ThinkingLevel | undefined,
): string | null {
  const eff = thinking ?? tierDefault
  if (!eff) return null
  return THINKING_LABELS_SHORT[eff] ?? eff
}

function projectSubagents(items: readonly SubagentItem[] | undefined): StatuslineSubagentSummary[] {
  if (!items || items.length === 0) return []
  const active = items.filter((it) => it.state === 'running' || it.state === 'queued')
  const picked = (active.length > 0 ? active : items).slice(0, 3)
  return picked.map((it) => {
    const running = it.state === 'running' || it.state === 'queued'
    const failed = it.state === 'failed' || it.state === 'error' || Boolean(it.timed_out)
    return {
      id: it.child_id,
      label: it.name || it.task_summary || it.child_id.slice(0, 8),
      model: shortModelLabel(it.actual_model || it.model),
      running,
      failed,
      statusLabel: running ? bi("Running", "运行中") : failed ? bi("Failed", "失败") : bi("Done", "完成"),
    }
  })
}

export function deriveStatuslineSnapshot(input: DeriveStatuslineInput): StatuslineSnapshot {
  const snapUsage = input.usageSnapshot?.context_usage ?? null
  const liveUsage = input.liveContextUsage ?? input.meta?.contextUsage ?? null
  const contextUsage =
    liveUsage && snapUsage
      ? liveUsage.observed_at_ms >= snapUsage.observed_at_ms
        ? liveUsage
        : snapUsage
      : (liveUsage ?? snapUsage)

  // Session metadata carries live run lifecycle events. Usage snapshots may
  // be delayed after a turn ends, and archived sessions are never running.
  const windowNumber = Math.max(0, ...[snapUsage?.epoch_no, liveUsage?.epoch_no, input.activationEpoch].filter((n): n is number => typeof n === 'number' && Number.isSafeInteger(n) && n > 0)) || null
  const running = Boolean(input.meta && !input.meta.archived && input.meta.activeRunId)
  const usageSummary =
    input.usageSnapshot?.session_usage ?? input.usageSnapshot?.active_turn_usage ?? null
  const tierBinding = input.meta
    ? input.tiers.find((t) => t.tier === input.meta?.activeTier)
    : undefined
  const modelShort = shortModelLabel(
    contextUsage?.model_id ||
      input.meta?.explicitModel ||
      input.meta?.model ||
      tierBinding?.primary.model_id,
  )
  const effortLabel = resolveEffortLabel(
    input.meta?.thinking,
    tierBinding?.primary.default_thinking,
  )

  return {
    context: deriveContextMetric(
      contextUsage,
      windowNumber,
      input.globalContextWindow,
      input.features,
      input.isClaudeProvider,
    ),
    cache: deriveCacheMetric(
      input.usageSnapshot,
      input.cacheTtl,
      contextUsage?.observed_at_ms,
      running,
      usageSummary,
      input.nowMs,
    ),
    tokens: deriveTokensMetric(usageSummary),
    quotas: deriveQuotaWindows(
      input.quotaBuckets,
      input.usageSnapshot?.current_provider?.quota_bucket_ids ?? [],
      input.usageSnapshot?.current_provider?.provider_id ?? contextUsage?.provider_id,
      input.nowMs,
    ),
    subagentCount: input.meta?.subagentCount ?? 0,
    subagents: projectSubagents(input.subagents),
    running,
    modelShort,
    effortLabel,
    healthWarning: resolveHealthWarning(input.systemHealth),
  }
}
