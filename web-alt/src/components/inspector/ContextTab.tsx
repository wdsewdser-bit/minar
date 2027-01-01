import { bi } from '../../theme/i18n.ts'
import { serverText } from '../../protocol/i18n/serverText.ts'
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  Show,
  untrack,
} from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import type { SystemHealthResponse, SystemHealthVolumeRaw } from '../../protocol/rpc/wire.ts'
import { effectiveHandoffPercent } from '../../protocol/state/features.ts'
import type { CacheKeepaliveStatus, ContextUsage, TurnUsageSummary } from '../../protocol/types.ts'
import { contextSourceLabelZh, TELEMETRY_COPY } from '../../theme/copy.ts'
import {
  Badge,
  type BadgeTone,
  ErrorAlert,
  MeterBar,
  type MeterTone,
  SettingCard,
  SettingRow,
} from '../Primitives.tsx'
import { LifetimeUsageCard } from './LifetimeUsageCard.tsx'
import {
  formatByteSize,
  formatClockTime,
  formatCompactTokens,
  formatCountdownMs,
  formatErrorText,
  shortModelName,
  thinkingLabelZh,
} from './types.ts'

export interface ContextTabProps {
  readonly controller: MinarController
  readonly changedFiles: number
  readonly refreshNonce?: number
}

interface PromptCacheView {
  readonly statusLabel: string
  readonly badgeTone: BadgeTone
  readonly remainingLabel: string
  readonly shouldTick: boolean
}

const DEFAULT_TTL_SECS = 300

const TOKENIZER_LABELS: Record<NonNullable<ContextUsage['text_tokenizer_source']>, string> = {
  open_ai_mapped: bi("OpenAI published encoding (text estimate)", "OpenAI 公布的分词编码（文本估算）"),
  open_ai_proxy: bi("OpenAI proxy encoding (approximate)", "OpenAI 代理编码（近似）"),
  gemma3_mapped: bi("Gemma 3 encoding (text estimate)", "Gemma 3 分词编码（文本估算）"),
  gemma3_proxy: bi("Gemma 3 proxy encoding (approximate)", "Gemma 3 代理编码（近似）"),
  claude_reconstructed: bi("Reconstructed Claude tokenizer (text estimate)", "Claude 重建分词器（文本估算）"),
  heuristic: bi("Heuristic estimate", "启发式估算"),
}

function positiveFinite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : null
}

function finiteNum(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function formatRoleZh(role: string | undefined): string {
  if (!role) return bi("Disk", "磁盘")
  const map: Readonly<Record<string, string>> = {
    data: bi("Data", "数据"),
    release: bi("Program", "程序"),
    workspace: bi("Workspace", "工作区"),
  }
  return role
    .split('+')
    .map((part) => map[part.trim()] ?? part.trim())
    .join('/')
}

function formatVolumeLabel(vol: SystemHealthVolumeRaw): string {
  const roleText = formatRoleZh(vol.role)
  return vol.label ? `${vol.label} (${roleText})` : roleText
}

function formatKeepaliveSummary(
  status: CacheKeepaliveStatus | null | undefined,
  turnRunning: boolean,
  configEnabled: boolean | undefined,
): string {
  if (turnRunning) return bi("Turn keepalive active", "回合保活中")
  if (!status) {
    if (configEnabled === false) return bi("Disabled", "已关闭")
    if (configEnabled === true) return bi("Enabled", "已开启")
    return '—'
  }
  const count = status.count ?? 0
  const max = status.max_idle_keepalives ?? 0
  const ratio = max > 0 ? `${count}/${max}` : `${count}`
  const reasonMap: Readonly<Record<string, string>> = {
    disabled: bi("Disabled", "已关闭"),
    awaiting_baseline: bi("Awaiting baseline", "等待基线"),
    prefix_too_small: bi("Prefix too small", "前缀过小"),
    idle_limit: bi(`Limit reached ${ratio}`, `已达上限 ${ratio}`),
    failure_limit: bi("Stopped after repeated failures", "连续失败已停"),
    quota_limit: bi("Stopped due to quota", "额度受限已停"),
    ttl_expired: bi("TTL expired", "TTL 已过期"),
    context_changed: bi("Context changed", "上下文已变更"),
    model_or_effort_changed: bi("Model changed", "模型已变更"),
    backend_changed: bi("Awaiting next update", "等待下轮刷新"),
    configuration_changed: bi("Awaiting next update", "等待下轮刷新"),
    ttl_configuration_changed: bi("Awaiting next update", "等待下轮刷新"),
  }
  if (status.reason && reasonMap[status.reason]) return reasonMap[status.reason]
  if (status.reason && status.reason !== 'turn_running') return `${ratio} ${serverText(status.reason)}`
  if (status.reason === 'turn_running') return bi('Awaiting next update', '等待下轮刷新')
  if (status.next_at_ms) return bi(`${ratio} next ${formatClockTime(status.next_at_ms)}`, `${ratio} 下次 ${formatClockTime(status.next_at_ms)}`)
  return status.background_active ? bi(`${ratio} background keepalive`, `${ratio} 后台保活`) : bi(`Active ${ratio}`, `活跃 ${ratio}`)
}

function formatLastUsageLine(usage: TurnUsageSummary): string {
  const parts = [
    `↑${formatCompactTokens(usage.input_tokens)}`,
    `↓${formatCompactTokens(usage.output_tokens)}`,
  ]
  const hitPct = Math.round(Math.max(0, Math.min(1, usage.cache_hit_rate)) * 100)
  if (usage.cache_read_tokens > 0 || hitPct > 0) {
    parts.push(`${TELEMETRY_COPY.cacheShortPrefix} ${hitPct}%`)
  }
  return parts.join('  ')
}

function resolveHealthBlocker(health: SystemHealthResponse): string | null {
  if (health.hot_draining) return bi("Service is switching live; wait for recovery", "服务正在热切换，稍候恢复")
  const blockers = Array.isArray(health.hot_deploy_blockers)
    ? health.hot_deploy_blockers.filter(
        (x): x is string => typeof x === 'string' && x.trim().length > 0,
      )
    : []
  if (blockers.length > 0) return bi(`Waiting: ${blockers.map(serverText).join(', ')}`, `等待：${blockers.map(serverText).join('、')}`)
  if (health.disks?.fail_closed) return bi("Critically low disk space", "磁盘空间严重不足")
  if (health.disks?.warning_below_threshold) return bi("Low disk space", "磁盘空间偏低")
  return null
}

function collectCacheRemaining(
  snap: ReturnType<MinarController['usageSnapshot']>,
  storeCache: ReturnType<MinarController['store']['cacheTtl']>,
  contextObservedAtMs: number | undefined,
  now: number,
): { readonly remainingMs: number | null; readonly noTtl: boolean; readonly known: boolean } {
  const keepalive = snap?.cache_keepalive ?? null
  const noTtl = [snap?.cache_ttl_ms, keepalive?.ttl_ms, keepalive?.ttl_secs].some(
    (v) => typeof v === 'number' && v <= 0,
  )
  const serverTtlMs = positiveFinite(snap?.cache_ttl_ms) ?? positiveFinite(keepalive?.ttl_ms)
  const ttlSecs =
    positiveFinite(keepalive?.ttl_secs) ??
    (serverTtlMs !== null ? Math.round(serverTtlMs / 1000) : DEFAULT_TTL_SECS)
  const baseMs = Math.min(positiveFinite(storeCache.observedAtMs) ?? now, now)
  const latestActivity = Math.max(
    positiveFinite(snap?.cache_last_activity_ms ?? keepalive?.last_activity_ms) ?? 0,
    positiveFinite(contextObservedAtMs) ?? 0,
  )

  const candidates = [
    finiteNum(snap?.cache_expires_at_ms),
    finiteNum(keepalive?.expires_at_ms),
    !noTtl && latestActivity > 0 ? latestActivity + ttlSecs * 1000 : null,
    ...[snap?.cache_ttl_remaining_ms, keepalive?.remaining_ms, storeCache.remainingMs].map(
      (rem) => {
        const val = finiteNum(rem)
        return val !== null ? baseMs + val : null
      },
    ),
  ].filter((v): v is number => v !== null)

  const isUnknown = snap?.cache_status === 'unknown' || keepalive?.cache_status === 'unknown'
  const known = !noTtl && !isUnknown
  const rawLeft = candidates.length > 0 ? Math.max(0, Math.max(...candidates) - now) : null
  return { remainingMs: rawLeft === 0 && !known ? null : rawLeft, noTtl, known }
}

function derivePromptCacheView(
  snap: ReturnType<MinarController['usageSnapshot']>,
  storeCache: ReturnType<MinarController['store']['cacheTtl']>,
  contextObservedAtMs: number | undefined,
  running: boolean,
  now: number,
): PromptCacheView {
  const keepalive = snap?.cache_keepalive ?? null
  const { remainingMs, noTtl, known } = collectCacheRemaining(
    snap,
    storeCache,
    contextObservedAtMs,
    now,
  )
  const isActiveTurn = running

  if (isActiveTurn) {
    const activeLeft = Boolean(remainingMs && remainingMs > 0)
    return {
      statusLabel: TELEMETRY_COPY.cacheActive,
      badgeTone: 'running',
      remainingLabel: activeLeft ? formatCountdownMs(remainingMs) : TELEMETRY_COPY.cacheActive,
      shouldTick: activeLeft,
    }
  }
  if (remainingMs !== null && remainingMs > 0) {
    return {
      statusLabel: TELEMETRY_COPY.cacheWarm,
      badgeTone: 'ok',
      remainingLabel: formatCountdownMs(remainingMs),
      shouldTick: true,
    }
  }
  const isExpired =
    remainingMs === 0 || snap?.cache_status === 'expired' || keepalive?.cache_status === 'expired'
  if (known && isExpired) {
    return { statusLabel: bi("Expired", "已过期"), badgeTone: 'attn', remainingLabel: '00:00', shouldTick: false }
  }
  return {
    statusLabel: bi("No baseline", "无基线"),
    badgeTone: 'neutral',
    remainingLabel: noTtl ? bi("No TTL", "无 TTL") : '—',
    shouldTick: false,
  }
}

export function ContextTab(props: ContextTabProps): JSX.Element {
  const [nowMs, setNowMs] = createSignal(Date.now())
  const [refreshing, setRefreshing] = createSignal(false)
  const [refreshError, setRefreshError] = createSignal<string | null>(null)

  const activeSessionId = () => props.controller.store.activeSessionId()
  const activeSession = createMemo(() => {
    const sid = activeSessionId()
    return sid ? props.controller.store.session(sid) : null
  })
  const sessionMeta = createMemo(() => activeSession()?.meta() ?? null)
  const isConnected = () => props.controller.store.connection().status === 'connected'

  const handleRefresh = async (): Promise<void> => {
    if (refreshing()) return
    setRefreshing(true)
    setRefreshError(null)
    try {
      const results = await Promise.allSettled([
        props.controller.refreshUsage(true),
        props.controller.refreshLifetimeUsage(),
        props.controller.refreshSystemHealth(),
      ])
      const rejected = results.find((r): r is PromiseRejectedResult => r.status === 'rejected')
      if (rejected) setRefreshError(formatErrorText(rejected.reason))
    } finally {
      setRefreshing(false)
    }
  }

  let lastRefreshNonce = untrack(() => props.refreshNonce ?? 0)
  createEffect(() => {
    const nonce = props.refreshNonce ?? 0
    if (nonce <= lastRefreshNonce) return
    lastRefreshNonce = nonce
    if (isConnected()) void handleRefresh()
  })

  createEffect(() => {
    void activeSessionId()
    if (!isConnected()) return
    if (props.controller.usageSnapshot() === null) {
      void props.controller.refreshUsage().catch(() => undefined)
    }
    if (props.controller.systemHealth() === null) {
      void props.controller.refreshSystemHealth().catch(() => undefined)
    }
  })

  const contextUsage = createMemo<ContextUsage | null>(() => {
    const live = activeSession()?.contextUsage()
    const snap = props.controller.usageSnapshot()?.context_usage
    if (live && snap) return live.observed_at_ms >= snap.observed_at_ms ? live : snap
    return live ?? snap ?? null
  })

  const handoffThresholds = createMemo(() => {
    const features = props.controller.store.features()
    const providerId =
      contextUsage()?.provider_id ?? props.controller.usageSnapshot()?.current_provider?.provider_id
    const provider = providerId
      ? props.controller.providers().find((p) => p.provider_id === providerId)
      : undefined
    const isClaude = provider?.kind === 'claude-bridge' || provider?.kind === 'claude'
    return effectiveHandoffPercent(
      features.handoff_soft_remind_percent ?? null,
      features.handoff_force_percent ?? null,
      isClaude,
    )
  })

  const contextMetrics = createMemo(() => {
    const usage = contextUsage()
    const used = typeof usage?.context_tokens === 'number' ? usage.context_tokens : null
    const limit =
      typeof usage?.context_window === 'number' && usage.context_window > 0
        ? usage.context_window
        : props.controller.globalContextWindow()
    let percent: number | null = null
    if (typeof usage?.used_percent === 'number' && Number.isFinite(usage.used_percent)) {
      percent = Math.min(100, Math.max(0, Math.round(usage.used_percent)))
    } else if (used !== null && limit > 0) {
      percent = Math.min(100, Math.max(0, Math.round((used / limit) * 100)))
    }
    const tokenLine =
      used !== null
        ? `${formatCompactTokens(used)} / ${limit > 0 ? formatCompactTokens(limit) : '—'} tokens`
        : limit > 0
          ? bi(`Limit ${formatCompactTokens(limit)} tokens`, `上限 ${formatCompactTokens(limit)} tokens`)
          : bi("No usage", "暂无用量")
    return { percent, tokenLine }
  })

  const meterTone = createMemo<MeterTone>(() => {
    const pct = contextMetrics().percent
    if (pct === null) return 'muted'
    const { urge, force } = handoffThresholds()
    if (pct >= force || pct >= 90) return 'bad'
    if (pct >= urge || pct >= 70) return 'attn'
    return 'accent'
  })

  const turnRunning = createMemo(() => {
    const meta = sessionMeta()
    return Boolean(meta && !meta.archived && meta.activeRunId)
  })

  const promptCache = createMemo<PromptCacheView>(() =>
    derivePromptCacheView(
      props.controller.usageSnapshot(),
      props.controller.usageSnapshot() ? props.controller.store.cacheTtl() : { remainingMs: null, observedAtMs: null },
      contextUsage()?.observed_at_ms,
      turnRunning(),
      nowMs(),
    ),
  )

  createEffect(() => {
    if (!promptCache().shouldTick) return
    const timer = setInterval(() => setNowMs(Date.now()), 1000)
    onCleanup(() => clearInterval(timer))
  })

  const activeModelSummary = createMemo(() => {
    const meta = sessionMeta()
    const ctx = contextUsage()
    let model = shortModelName(ctx?.model_id || meta?.explicitModel || meta?.model)
    let effort = meta?.thinking
    if (!model && meta) {
      const tierInfo = props.controller.store.tiers().find((t) => t.tier === meta.activeTier)
      if (tierInfo) {
        model = shortModelName(tierInfo.primary.model_id)
        effort = effort ?? tierInfo.primary.default_thinking
      }
    }
    const effortText = thinkingLabelZh(effort)
    if (!model && !effortText) return '—'
    return model && effortText ? `${model}  ${effortText}` : model || effortText
  })

  const sessionUsage = createMemo(() => props.controller.usageSnapshot()?.session_usage ?? null)
  const activeTurnUsage = createMemo(
    () => props.controller.usageSnapshot()?.active_turn_usage ?? null,
  )

  const cacheHitRateLabel = createMemo(() => {
    const u = sessionUsage()
    if (!u) return '—'
    return `${Math.round(Math.max(0, Math.min(1, u.cache_hit_rate)) * 1000) / 10}%`
  })

  const keepaliveLabel = createMemo(() =>
    formatKeepaliveSummary(
      props.controller.usageSnapshot()?.cache_keepalive,
      turnRunning(),
      props.controller.cacheKeepalive()?.enabled,
    ),
  )

  const health = () => props.controller.systemHealth()
  const healthVolumes = createMemo<readonly SystemHealthVolumeRaw[]>(() => {
    const raw = health()?.disks?.volumes
    return Array.isArray(raw) ? raw : []
  })
  const healthHotReady = createMemo(() => {
    const h = health()
    if (!h) return true
    const blockers = Array.isArray(h.hot_deploy_blockers) ? h.hot_deploy_blockers : []
    return h.hot_deploy_ready !== false && !h.hot_draining && blockers.length === 0
  })
  const healthDbLabel = createMemo(() => {
    const db = health()?.database
    if (!db || typeof db.db_bytes !== 'number') return null
    const main = formatByteSize(db.db_bytes)
    return typeof db.wal_bytes === 'number' ? `${main} / WAL ${formatByteSize(db.wal_bytes)}` : main
  })
  const healthSchemaCommit = createMemo(() => {
    const h = health()
    if (!h) return null
    const parts: string[] = []
    if (typeof h.database?.schema_version === 'number') parts.push(`v${h.database.schema_version}`)
    if (typeof h.backend_commit === 'string' && h.backend_commit)
      parts.push(h.backend_commit.slice(0, 8))
    return parts.length > 0 ? parts.join(' / ') : null
  })
  const healthBlocker = createMemo(() => {
    const h = health()
    return h ? resolveHealthBlocker(h) : null
  })

  return (
    <div class="flex h-full flex-col gap-4 overflow-y-auto px-3.5 pt-3 pb-5">
      <ErrorAlert message={refreshError()} />

      <div data-testid="context-window-card" class="flex flex-col gap-2">
        <div class="flex items-baseline justify-between gap-2">
          <span class="truncate font-mono text-[13px] font-medium text-title tabular-nums">
            {contextMetrics().tokenLine}
          </span>
          <span
            class={`shrink-0 font-mono text-[15px] font-semibold tabular-nums ${
              meterTone() === 'bad'
                ? 'text-bad'
                : meterTone() === 'attn'
                  ? 'text-attn'
                  : meterTone() === 'muted'
                    ? 'text-muted'
                    : 'text-accent'
            }`}
          >
            {contextMetrics().percent !== null ? `${contextMetrics().percent}%` : '—'}
          </span>
        </div>
        <MeterBar value={contextMetrics().percent ?? 0} tone={meterTone()} height={6} />
        <div class="flex items-center justify-between text-[11px] text-muted tabular-nums">
          <span>{`${TELEMETRY_COPY.handoffSoftRemind} ${handoffThresholds().urge}%`}</span>
          <span>{`${TELEMETRY_COPY.handoffAutoRollover} ${handoffThresholds().force}%`}</span>
        </div>
      </div>

      <SettingCard title={bi("Session overview", "会话概览")} testID="context-counts-card">
        <SettingRow label={TELEMETRY_COPY.contextSource}>
          <span class="text-[12px] font-medium text-title">
            {contextSourceLabelZh(contextUsage()?.source)}
            <Show
              when={
                contextUsage()?.source === 'local_estimated' &&
                contextUsage()?.text_tokenizer_source
              }
            >
              {(source) => (
                <span class="block text-[10px] text-muted">{TOKENIZER_LABELS[source()]}</span>
              )}
            </Show>
          </span>
        </SettingRow>
        <SettingRow label={bi("Work notes", "工作备忘")} divider>
          <span class="font-mono text-[12px] font-medium text-title tabular-nums">
            {sessionMeta()?.ledgerCount ?? 0}
          </span>
        </SettingRow>
        <SettingRow label={bi("Changed files", "变更文件")} divider>
          <span class="font-mono text-[12px] font-medium text-title tabular-nums">
            {props.changedFiles}
          </span>
        </SettingRow>
        <SettingRow label={bi("Messages", "消息数")} divider>
          <span class="font-mono text-[12px] font-medium text-title tabular-nums">
            {activeSession()?.messages().length ?? 0}
          </span>
        </SettingRow>
        <SettingRow label={bi("Cache hit rate", "缓存命中率")} divider>
          <span
            class={`font-mono text-[12px] font-medium tabular-nums ${
              sessionUsage() ? 'text-ok' : 'text-muted'
            }`}
          >
            {cacheHitRateLabel()}
          </span>
        </SettingRow>
        <Show when={activeTurnUsage()}>
          {(turn) => (
            <SettingRow label={bi("Turn usage", "本轮用量")} divider>
              <span class="font-mono text-[11px] text-muted tabular-nums">
                {formatLastUsageLine(turn())}
              </span>
            </SettingRow>
          )}
        </Show>
      </SettingCard>

      <SettingCard title={bi("Prompt cache", "提示词缓存")} testID="context-cache-card">
        <SettingRow label={bi("Status", "状态")}>
          <Badge label={promptCache().statusLabel} tone={promptCache().badgeTone} />
        </SettingRow>
        <SettingRow label={bi("Remaining TTL", "剩余 TTL")} divider>
          <span class="font-mono text-[12px] font-medium text-title tabular-nums">
            {promptCache().remainingLabel}
          </span>
        </SettingRow>
        <SettingRow label={bi("Idle keepalive", "空闲保活")} divider>
          <span class="text-[12px] text-ink tabular-nums">{keepaliveLabel()}</span>
        </SettingRow>
        <SettingRow label={bi("Current model", "当前模型")} divider>
          <span class="font-mono text-[11px] text-ink">{activeModelSummary()}</span>
        </SettingRow>
      </SettingCard>

      <LifetimeUsageCard usage={props.controller.lifetimeUsage()} />

      <Show when={health()}>
        {(h) => (
          <SettingCard title={bi("Service and disk", "服务与磁盘")} testID="context-health-card">
            <SettingRow label={bi("Hot update", "热更新")}>
              <Badge
                label={healthHotReady() ? bi("Ready", "就绪") : h().hot_draining ? bi("Switching", "切换中") : bi("Waiting", "等待中")}
                tone={healthHotReady() ? 'ok' : 'attn'}
              />
            </SettingRow>
            <For each={healthVolumes()}>
              {(vol) => {
                const pct = (): number => {
                  if (typeof vol.used_percent === 'number' && Number.isFinite(vol.used_percent)) {
                    return Math.min(100, Math.max(0, Math.round(vol.used_percent)))
                  }
                  if (vol.total_bytes > 0) {
                    return Math.min(
                      100,
                      Math.max(
                        0,
                        Math.round(((vol.total_bytes - vol.free_bytes) / vol.total_bytes) * 100),
                      ),
                    )
                  }
                  return 0
                }
                const volTone = (): MeterTone =>
                  vol.status === 'critical'
                    ? 'bad'
                    : vol.status === 'warning' || vol.status === 'warn'
                      ? 'attn'
                      : 'ok'
                const meta = (): string => {
                  const free = formatByteSize(vol.free_bytes)
                  return vol.total_bytes > 0
                    ? bi(`${free} available / ${formatByteSize(vol.total_bytes)}`, `${free} 可用 / ${formatByteSize(vol.total_bytes)}`)
                    : bi(`${free} available`, `${free} 可用`)
                }
                return (
                  <SettingRow label={formatVolumeLabel(vol)} meta={meta()} divider>
                    <div class="w-[52px]">
                      <MeterBar value={pct()} tone={volTone()} height={5} />
                    </div>
                    <span class="min-w-[32px] text-right font-mono text-[11px] font-medium text-muted tabular-nums">
                      {`${pct()}%`}
                    </span>
                  </SettingRow>
                )
              }}
            </For>
            <Show when={healthDbLabel()}>
              {(db) => (
                <SettingRow label="SQLite / WAL" divider>
                  <span class="font-mono text-[11px] text-ink tabular-nums">{db()}</span>
                </SettingRow>
              )}
            </Show>
            <Show when={healthSchemaCommit()}>
              {(ver) => (
                <SettingRow label={bi("Version", "版本")} divider>
                  <span class="font-mono text-[11px] text-muted tabular-nums">{ver()}</span>
                </SettingRow>
              )}
            </Show>
            <Show when={healthBlocker()}>
              {(blk) => (
                <div class="my-2 rounded-[6px] bg-attn-bg px-2.5 py-1.5 text-[11px] text-attn-text">
                  {blk()}
                </div>
              )}
            </Show>
          </SettingCard>
        )}
      </Show>
    </div>
  )
}
