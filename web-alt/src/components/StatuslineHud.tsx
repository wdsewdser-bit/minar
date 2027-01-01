import { createEffect, createMemo, createSignal, For, type JSX, onCleanup, Show } from 'solid-js'
import { lifetimeCost, lifetimeNumber } from '../kernel/lifetimeUsage.ts'
import type { MinarController, SessionMeta } from '../kernel/store.ts'
import {
  deriveStatuslineSnapshot,
  formatCountdownShort,
  type StatuslineQuotaWindow,
  type StatuslineSnapshot,
  type TelemetryTone,
} from '../kernel/telemetry.ts'
import { TELEMETRY_COPY } from '../theme/copy.ts'
import { useTheme } from '../theme/useTheme.tsx'
import { Icon } from './Icon.tsx'
import {
  Badge,
  HoverMetricRow,
  InfoHoverCard,
  MeterBar,
  PopoverBox,
  type MeterTone,
  ProgressRing,
  StatusDot,
  WithTooltip,
} from './Primitives.tsx'

export interface StatuslineHudProps {
  readonly controller: MinarController
  readonly sessionMeta: SessionMeta | null
  readonly onOpenContextTab?: () => void
  readonly onOpenAgentsTab?: () => void
}

function toMeterTone(tone: TelemetryTone): MeterTone {
  if (tone === 'bad') return 'bad'
  if (tone === 'attn') return 'attn'
  if (tone === 'ok') return 'ok'
  if (tone === 'muted') return 'muted'
  return 'hud'
}

function contextToneText(tone: TelemetryTone): string {
  if (tone === 'bad') return 'text-bad'
  if (tone === 'attn') return 'text-attn-text'
  return 'text-hud-context'
}

function quotaToneText(tone: TelemetryTone): string {
  if (tone === 'bad') return 'text-bad'
  if (tone === 'attn') return 'text-attn-text'
  return 'text-hud-quota'
}

function quotaBarFill(tone: TelemetryTone): string {
  if (tone === 'bad') return 'bg-bad'
  if (tone === 'attn') return 'bg-attn'
  return 'bg-hud-quota'
}

function Sep(props: { readonly always?: boolean }): JSX.Element {
  return (
    <span
      aria-hidden="true"
      class={`mx-1 h-3 w-px shrink-0 bg-edge/65 ${props.always ? 'inline-block' : 'hidden sm:inline-block'}`}
    />
  )
}

function QuotaPillItem(props: {
  readonly item: StatuslineQuotaWindow
  readonly compact: boolean
  readonly onClick: () => void
}): JSX.Element {
  const label = (): string =>
    props.item.id === 'five_hour' ? TELEMETRY_COPY.quotaFiveHour : TELEMETRY_COPY.quotaWeekly
  const meterTone = (): MeterTone =>
    props.item.tone === 'bad' ? 'bad' : props.item.tone === 'attn' ? 'attn' : 'accent'
  return (
    <InfoHoverCard
      width={220}
      testID={`statusline-quota-card-${props.item.id}`}
      trigger={
        <button
          type="button"
          data-testid={`statusline-quota-${props.item.id}`}
          onClick={props.onClick}
          class={`inline-flex h-[20px] shrink-0 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 transition-[background-color,transform] duration-150 hover:bg-hover-paper active:scale-[0.98] ${quotaToneText(props.item.tone)}`}
        >
          <Icon name={props.item.id === 'five_hour' ? 'clock' : 'calendar'} size={12} />
          <span class="relative h-[4.5px] w-7 overflow-hidden rounded-full bg-edge/55">
            <span
              style={{ width: `${Math.max(4, props.item.usedPercent)}%` }}
              class={`block h-full rounded-full transition-[width] duration-200 ${quotaBarFill(props.item.tone)}`}
            />
          </span>
          <span class="font-medium tabular-nums">{`${props.item.usedPercent}%`}</span>
          <Show when={!props.compact && props.item.resetLabel}>
            {(r) => <span class="text-[11px] font-normal opacity-80">{r()}</span>}
          </Show>
        </button>
      }
    >
      <div class="flex items-center justify-between gap-2">
        <span class="font-medium text-title">{label()}</span>
        <span class={`font-semibold tabular-nums ${quotaToneText(props.item.tone)}`}>
          {`${props.item.usedPercent}%`}
        </span>
      </div>
      <MeterBar value={props.item.usedPercent} tone={meterTone()} height={4} />
      <Show when={props.item.resetLabel}>
        {(r) => <HoverMetricRow label={TELEMETRY_COPY.quotaResetIn} value={r()} />}
      </Show>
    </InfoHoverCard>
  )
}

/**
 * Borderless, icon-led telemetry HUD floating cleanly above the composer —
 * inspired by `agy-zh-pack`'s crisp visual rhythm, harmonized strictly into
 * Claude / ChatGPT's own palette tokens and backed exclusively by Minar's real
 * `/rpc` telemetry.
 */
export function StatuslineHud(props: StatuslineHudProps): JSX.Element {
  const theme = useTheme()
  // Slow 30s clock for full telemetry snapshot (quota reset labels) + isolated 1Hz clock for TTL countdown only
  const [slowClockMs, setSlowClockMs] = createSignal(Date.now())
  const [ttlClockMs, setTtlClockMs] = createSignal(Date.now())

  const activeSessionId = () => props.controller.store.activeSessionId()
  const activeSession = createMemo(() => {
    const sid = activeSessionId()
    return sid ? props.controller.store.session(sid) : null
  })

  const isClaudeProvider = createMemo(() => {
    const providerId =
      props.sessionMeta?.contextUsage?.provider_id ??
      props.controller.usageSnapshot()?.current_provider?.provider_id
    if (!providerId) return false
    const provider = props.controller.providers().find((p) => p.provider_id === providerId)
    return provider?.kind === 'claude-bridge' || provider?.kind === 'claude'
  })

  const snapshot = createMemo<StatuslineSnapshot>(() => {
    const sid = activeSessionId()
    return deriveStatuslineSnapshot({
      meta: props.sessionMeta,
      liveContextUsage: activeSession()?.contextUsage(),
      usageSnapshot: props.controller.usageSnapshot(),
      cacheTtl: props.controller.store.cacheTtl(),
      quotaBuckets: props.controller.store.quotaBuckets(),
      subagents: sid ? props.controller.subagentsBySession()[sid] : undefined,
      features: props.controller.store.features(),
      tiers: props.controller.store.tiers(),
      globalContextWindow: props.controller.globalContextWindow(),
      systemHealth: props.controller.systemHealth(),
      isClaudeProvider: isClaudeProvider(),
      nowMs: slowClockMs(),
    })
  })

  // Isolated 1Hz countdown string so ticking `mm:ss` never recomputes the full telemetry snapshot
  const liveCacheRemainingLabel = createMemo<string | null>(() => {
    const ca = snapshot().cache
    if (!ca.shouldTick || ca.expiresAtMs === null) return ca.remainingLabel
    const left = Math.max(0, ca.expiresAtMs - ttlClockMs())
    return left > 0 ? formatCountdownShort(left) : null
  })

  let wasRunning = false
  createEffect(() => {
    const sid = activeSessionId()
    const connected = props.controller.store.connection().status === 'connected'
    const runningNow = Boolean(props.sessionMeta?.activeRunId)
    if (connected && sid && wasRunning && !runningNow) {
      void props.controller.refreshUsage().catch(() => undefined)
    }
    wasRunning = runningNow
  })

  createEffect(() => {
    const sid = activeSessionId()
    const connected = props.controller.store.connection().status === 'connected'
    if (connected && sid) {
      void props.controller.refreshUsage().catch(() => undefined)
    }
  })

  createEffect(() => {
    const expiresAt = snapshot().cache.expiresAtMs
    if (!snapshot().cache.shouldTick || expiresAt === null) return
    const timer = setInterval(() => {
      const now = Date.now()
      setTtlClockMs(now)
      if (now >= expiresAt) setSlowClockMs(now)
    }, 1000)
    onCleanup(() => clearInterval(timer))
  })

  createEffect(() => {
    if (snapshot().quotas.length === 0) return
    const timer = setInterval(() => setSlowClockMs(Date.now()), 30_000)
    onCleanup(() => clearInterval(timer))
  })

  const [mobileDetailsOpen, setMobileDetailsOpen] = createSignal(false)
  const isCompact = (): boolean => theme.statuslineMode() === 'compact'

  const cacheSummaryText = (): string => {
    const ca = snapshot().cache
    if (ca.hitRatePercent !== null && ca.hitRatePercent > 0) {
      return `${TELEMETRY_COPY.cacheShortPrefix} ${ca.hitRatePercent}%`
    }
    if (ca.status === 'expired') return TELEMETRY_COPY.cacheExpiredShort
    if (ca.status === 'active') return TELEMETRY_COPY.cacheActive
    return TELEMETRY_COPY.cacheWarm
  }

  const cacheBadgeTone = (): 'ok' | 'running' | 'attn' | 'neutral' => {
    const st = snapshot().cache.status
    if (st === 'active') return 'running'
    if (st === 'warm') return 'ok'
    if (st === 'expired') return 'attn'
    return 'neutral'
  }

  const hasSecondRow = (): boolean =>
    !isCompact() && (snapshot().quotas.length > 0 || Boolean(snapshot().healthWarning))

  return (
    <Show when={props.sessionMeta && theme.statuslineMode() !== 'hidden'}>
      {/* On phones model/effort already live in the composer. Keep metrics in
          one tappable line; the inspector retains exact totals, TTL and quotas. */}
      <section
        class="minar-mobile-hud flex w-full min-w-0 items-center gap-1 text-[12px] tabular-nums sm:hidden"
        data-testid="statusline-mobile"
        aria-label="会话状态摘要"
      >
        <PopoverBox
          open={mobileDetailsOpen()}
          onOpenChange={setMobileDetailsOpen}
          placement="top-start"
          width={300}
          triggerClass="inline-flex min-w-0 flex-1"
          contentClass="flex flex-col gap-2 p-3 text-[12px]"
          trigger={<button
          data-testid="statusline-mobile-details"
          type="button"
          class="flex h-10 w-full min-w-0 cursor-pointer items-center gap-2 rounded-lg px-1 text-left hover:bg-hover-paper"
          aria-label="查看上下文、缓存、额度及会话累计用量"
          aria-expanded={mobileDetailsOpen()}
        >
          <span class={`inline-flex shrink-0 items-center gap-1 ${contextToneText(snapshot().context.tone)}`}>
            <ProgressRing value={snapshot().context.percent} tone={toMeterTone(snapshot().context.tone)} size={14} strokeWidth={2.3} />
            <span>{snapshot().context.percent}%</span>
          </span>
          <Show when={snapshot().cache.visible}>
            <span class={`inline-flex shrink-0 items-center gap-1 ${snapshot().cache.status === 'expired' ? 'text-attn-text' : 'text-hud-cache'}`}>
              <Icon name="database" size={13} />
              <span>{snapshot().cache.hitRatePercent !== null ? `${snapshot().cache.hitRatePercent}%` : '--'}</span>
            </span>
          </Show>
          <For each={snapshot().quotas}>
            {(q) => (
              <span class={`inline-flex shrink-0 items-center gap-0.5 ${quotaToneText(q.tone)}`} title={q.id === 'five_hour' ? TELEMETRY_COPY.quotaFiveHour : TELEMETRY_COPY.quotaWeekly}>
                <Icon name={q.id === 'five_hour' ? 'clock' : 'calendar'} size={13} />
                {q.usedPercent}%
              </span>
            )}
          </For>
          <Show when={snapshot().running || snapshot().healthWarning}>
            <span class="shrink-0" aria-label={snapshot().running ? "运行中" : "状态提醒"}>
              <StatusDot tone={snapshot().running ? 'running' : 'attn'} size={7} />
            </span>
          </Show>
          <Icon name="chevron" size={12} class="ml-auto shrink-0 text-muted" />
        </button>}
        >
          <div data-testid="statusline-mobile-breakdown" class="flex min-w-0 flex-col gap-2">
            <div class="font-semibold text-title break-words">{snapshot().modelShort} {snapshot().effortLabel}</div>
            <HoverMetricRow label={TELEMETRY_COPY.contextTitle} value={`${snapshot().context.percent}% / ${snapshot().context.compactReadout}`} />
            <HoverMetricRow label={TELEMETRY_COPY.contextSource} value={snapshot().context.sourceLabel} />
            <Show when={snapshot().cache.visible}>
              <HoverMetricRow label={TELEMETRY_COPY.cacheTitle} value={cacheSummaryText()} />
              <Show when={liveCacheRemainingLabel()}>
                {(ttl) => <HoverMetricRow label={TELEMETRY_COPY.cacheRemainingTtl} value={ttl()} />}
              </Show>
            </Show>
            <Show when={snapshot().tokens}>
              {(tok) => <>
                <HoverMetricRow label={TELEMETRY_COPY.inputTokens} value={tok().inputTokens.toLocaleString()} />
                <HoverMetricRow label={TELEMETRY_COPY.outputTokens} value={tok().outputTokens.toLocaleString()} />
                <Show when={tok().cacheReadTokens > 0}><HoverMetricRow label={TELEMETRY_COPY.cacheReadTokens} value={tok().cacheReadTokens.toLocaleString()} /></Show>
                <Show when={tok().cacheWriteTokens > 0}><HoverMetricRow label={TELEMETRY_COPY.cacheWriteTokens} value={tok().cacheWriteTokens.toLocaleString()} /></Show>
              </>}
            </Show>
            <Show when={props.controller.lifetimeUsage()}>
              {(lifetime) => <>
                <HoverMetricRow label="会话累计 tokens" value={lifetimeNumber(lifetime().totals.total_tokens, lifetime().coverage.total)} />
                <HoverMetricRow label="等价费用" value={lifetimeCost(lifetime())} />
              </>}
            </Show>
            <For each={snapshot().quotas}>
              {(q) => <>
                <HoverMetricRow label={q.id === 'five_hour' ? TELEMETRY_COPY.quotaFiveHour : TELEMETRY_COPY.quotaWeekly} value={`${q.usedPercent}% / ${q.resetLabel || '--'}`} />
                <MeterBar value={q.usedPercent} tone={q.tone === 'bad' ? 'bad' : q.tone === 'attn' ? 'attn' : 'accent'} height={4} />
              </>}
            </For>
            <Show when={snapshot().healthWarning}>{(warning) => <p class="text-attn-text break-words">{warning()}</p>}</Show>
            <button type="button" data-testid="statusline-mobile-open-context" class="min-h-10 rounded-md border border-line px-3 text-title hover:bg-hover-paper" onClick={() => {setMobileDetailsOpen(false); props.onOpenContextTab?.()}}>完整上下文与用量</button>
          </div>
        </PopoverBox>
        <Show when={snapshot().subagentCount > 0}>
          <button
            type="button"
            data-testid="statusline-mobile-agents"
            class="inline-flex h-10 shrink-0 items-center gap-1 rounded-lg px-1 text-hud-quota hover:bg-hover-paper"
            aria-label={`查看子代理 ${snapshot().subagentCount}`}
            onClick={() => props.onOpenAgentsTab?.()}
          >
            <Icon name="agents" size={14} />
            <span>{snapshot().subagentCount}</span>
          </button>
        </Show>
      </section>
      <section
        data-testid="statusline-hud"
        data-mode={theme.statuslineMode()}
        aria-label="实时会话状态栏"
        class="hidden w-full flex-col gap-1 px-1.5 pb-0.5 text-[12px] leading-[18px] tabular-nums select-none sm:flex"
      >
        {/* Primary telemetry line — borderless, crisp semantic icons & color rhythm */}
        <div class="flex flex-wrap items-center gap-x-2 gap-y-1 sm:gap-x-0">
          {/* 1. Model & Thinking Effort (Channel 1: Theme Brand / Cobalt) */}
          <Show when={snapshot().modelShort}>
            {(model) => (
              <>
                <WithTooltip text={`当前模型：${model()}`}>
                  <button
                    type="button"
                    data-testid="statusline-model-btn"
                    onClick={() => props.onOpenContextTab?.()}
                    class="inline-flex h-[20px] max-w-[260px] shrink-0 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 font-medium text-hud-model transition-[background-color,transform] duration-150 hover:bg-hover-paper active:scale-[0.98]"
                  >
                    <Icon name="sparkle" size={12} />
                    <span class="truncate">{model()}</span>
                    <Show when={!isCompact() && snapshot().effortLabel}>
                      {(eff) => (
                        <span class="shrink-0 rounded-[4px] bg-hover-paper px-1 text-[10.5px] font-medium text-muted">
                          {eff()}
                        </span>
                      )}
                    </Show>
                  </button>
                </WithTooltip>
                <Sep />
              </>
            )}
          </Show>

          {/* 2. Context SVG Progress Ring + Zero-Punctuation Readout (L0) + Structured Card (L1) */}
          <InfoHoverCard
            width={248}
            testID="statusline-context-card"
            trigger={
              <button
                type="button"
                data-testid="statusline-context-btn"
                onClick={() => props.onOpenContextTab?.()}
                class={`inline-flex h-[20px] shrink-0 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 font-medium transition-[background-color,transform] duration-150 hover:bg-hover-paper active:scale-[0.98] ${contextToneText(snapshot().context.tone)}`}
              >
                <ProgressRing
                  value={snapshot().context.percent}
                  tone={toMeterTone(snapshot().context.tone)}
                  size={13}
                  strokeWidth={2.3}
                  testID="statusline-context-ring"
                />
                <span>{`${snapshot().context.percent}%`}</span>
              </button>
            }
          >
            <div class="flex items-center justify-between gap-2">
              <span class="font-medium text-title">{TELEMETRY_COPY.contextTitle}</span>
              <span
                class={`font-semibold tabular-nums ${contextToneText(snapshot().context.tone)}`}
              >
                {`${snapshot().context.percent}%`}
              </span>
            </div>
            <MeterBar
              value={snapshot().context.percent}
              tone={toMeterTone(snapshot().context.tone)}
              height={4}
            />
            <div class="flex flex-col gap-1 pt-0.5">
              <HoverMetricRow
                label={TELEMETRY_COPY.contextUsed}
                value={`${snapshot().context.compactReadout} tokens`}
              />
              <HoverMetricRow
                label={TELEMETRY_COPY.contextSource}
                value={snapshot().context.sourceLabel}
              />
              <HoverMetricRow
                label={TELEMETRY_COPY.handoffSoftRemind}
                value={`${snapshot().context.urgePercent}%`}
              />
              <HoverMetricRow
                label={TELEMETRY_COPY.handoffAutoRollover}
                value={`${snapshot().context.forcePercent}%`}
              />
            </div>
            <div class="border-t border-line pt-1.5 text-[11px] text-muted">
              {TELEMETRY_COPY.clickForContext}
            </div>
          </InfoHoverCard>

          {/* 3. Prompt Cache Hit Rate & Live TTL Countdown (L0 + Structured L1 Card) */}
          <Show when={snapshot().cache.visible}>
            <Sep />
            <InfoHoverCard
              width={236}
              testID="statusline-cache-card"
              trigger={
                <button
                  type="button"
                  data-testid="statusline-cache-btn"
                  onClick={() => props.onOpenContextTab?.()}
                  class={`inline-flex h-[20px] shrink-0 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 font-medium transition-[background-color,transform] duration-150 hover:bg-hover-paper active:scale-[0.98] ${
                    snapshot().cache.status === 'expired' ? 'text-attn-text' : 'text-hud-cache'
                  }`}
                >
                  <Icon name="database" size={12} />
                  <span>{cacheSummaryText()}</span>
                  <Show when={liveCacheRemainingLabel()}>
                    {(ttl) => (
                      <span
                        class={`rounded-[4px] px-1 text-[11px] font-medium ${
                          snapshot().cache.status === 'expired'
                            ? 'bg-attn-bg text-attn-text'
                            : 'bg-hud-cache-bg text-hud-cache'
                        }`}
                      >
                        {ttl()}
                      </span>
                    )}
                  </Show>
                </button>
              }
            >
              <div class="flex items-center justify-between gap-2">
                <span class="font-medium text-title">{TELEMETRY_COPY.cacheTitle}</span>
                <Badge label={snapshot().cache.statusLabel} tone={cacheBadgeTone()} />
              </div>
              <div class="flex flex-col gap-1">
                <Show when={snapshot().cache.hitRatePercent !== null}>
                  <HoverMetricRow
                    label={TELEMETRY_COPY.cacheHitRate}
                    value={`${snapshot().cache.hitRatePercent}%`}
                    valueClass="text-hud-cache"
                  />
                </Show>
                <Show when={liveCacheRemainingLabel()}>
                  {(ttl) => (
                    <HoverMetricRow label={TELEMETRY_COPY.cacheRemainingTtl} value={ttl()} />
                  )}
                </Show>
                <Show when={(snapshot().tokens?.cacheReadTokens ?? 0) > 0}>
                  <HoverMetricRow
                    label={TELEMETRY_COPY.cacheReadTokens}
                    value={(snapshot().tokens?.cacheReadTokens ?? 0).toLocaleString()}
                  />
                </Show>
              </div>
            </InfoHoverCard>
          </Show>

          {/* 4. Turn / Session Token I/O (zero-punctuation L0 + structured L1 card) */}
          <Show when={!isCompact() && snapshot().tokens}>
            {(tok) => (
              <>
                <Sep />
                <InfoHoverCard
                  width={232}
                  testID="statusline-tokens-card"
                  trigger={
                    <button
                      type="button"
                      data-testid="statusline-tokens-btn"
                      onClick={() => props.onOpenContextTab?.()}
                      class="inline-flex h-[20px] shrink-0 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 text-[11.5px] font-medium text-muted transition-[background-color,color,transform] duration-150 hover:bg-hover-paper hover:text-title active:scale-[0.98]"
                    >
                      <span>{`↑${tok().inputCompact}`}</span>
                      <span>{`↓${tok().outputCompact}`}</span>
                    </button>
                  }
                >
                  <div class="font-medium text-title">{TELEMETRY_COPY.tokensTitle}</div>
                  <div class="flex flex-col gap-1">
                    <HoverMetricRow
                      label={TELEMETRY_COPY.inputTokens}
                      value={tok().inputTokens.toLocaleString()}
                    />
                    <HoverMetricRow
                      label={TELEMETRY_COPY.outputTokens}
                      value={tok().outputTokens.toLocaleString()}
                    />
                    <Show when={tok().cacheReadTokens > 0}>
                      <HoverMetricRow
                        label={TELEMETRY_COPY.cacheReadTokens}
                        value={tok().cacheReadTokens.toLocaleString()}
                        valueClass="text-hud-cache"
                      />
                    </Show>
                    <Show when={tok().cacheWriteTokens > 0}>
                      <HoverMetricRow
                        label={TELEMETRY_COPY.cacheWriteTokens}
                        value={tok().cacheWriteTokens.toLocaleString()}
                      />
                    </Show>
                  </div>
                </InfoHoverCard>
              </>
            )}
          </Show>

          <Show when={props.controller.lifetimeUsage()}>
            {(lifetime) => (
              <>
                <Sep />
                <button
                  type="button"
                  title="会话累计消耗（含子代理） / 估算金额非实际账单"
                  data-testid="statusline-lifetime-usage"
                  onClick={() => props.onOpenContextTab?.()}
                  class="inline-flex h-[20px] shrink-0 cursor-pointer items-center gap-1 rounded-[5px] px-1 text-[11.5px] font-medium text-muted hover:bg-hover-paper hover:text-title"
                >
                  <span>
                    总 {lifetimeNumber(lifetime().totals.total_tokens, lifetime().coverage.total)}
                  </span>
                  <span>{lifetimeCost(lifetime())}</span>
                </button>
              </>
            )}
          </Show>

          {/* Compact-mode inline quotas */}
          <Show when={isCompact() && snapshot().quotas.length > 0}>
            <Sep />
            <For each={snapshot().quotas}>
              {(q) => <QuotaPillItem item={q} compact onClick={() => props.onOpenContextTab?.()} />}
            </For>
          </Show>

          {/* 5. Live Run / Subagent Status */}
          <Show when={snapshot().running || snapshot().subagentCount > 0}>
            <Sep />
            <Show when={snapshot().running}>
              <span
                data-testid="statusline-running-pill"
                class="inline-flex h-[20px] items-center gap-1.5 px-1 font-medium text-hud-cache"
              >
                <StatusDot tone="running" size={6} />
                <span>运行中</span>
              </span>
            </Show>
            <Show when={snapshot().subagentCount > 0 && snapshot().subagents.length === 0}>
              <WithTooltip text="查看子代理详情">
                <button
                  type="button"
                  data-testid="statusline-agents-btn"
                  onClick={() => props.onOpenAgentsTab?.()}
                  class="inline-flex h-[20px] cursor-pointer items-center gap-1 rounded-[5px] px-1 font-medium text-hud-quota transition-[background-color,transform] duration-150 hover:bg-hover-paper active:scale-[0.98]"
                >
                  <Icon name="agents" size={12} />
                  <span>{`子代理 ${snapshot().subagentCount}`}</span>
                </button>
              </WithTooltip>
            </Show>
          </Show>
        </div>

        {/* Optional Second Row: Subscription Quotas (5h / Weekly) & Health */}
        <Show when={hasSecondRow()}>
          <div class="flex flex-wrap items-center gap-x-2 gap-y-1 sm:gap-x-0">
            <For each={snapshot().quotas}>
              {(q, idx) => (
                <>
                  <Show when={idx() > 0}>
                    <Sep />
                  </Show>
                  <QuotaPillItem
                    item={q}
                    compact={false}
                    onClick={() => props.onOpenContextTab?.()}
                  />
                </>
              )}
            </For>
            <Show when={snapshot().healthWarning}>
              {(warn) => (
                <>
                  <Show when={snapshot().quotas.length > 0}>
                    <Sep />
                  </Show>
                  <button
                    type="button"
                    data-testid="statusline-health-warn"
                    onClick={() => props.onOpenContextTab?.()}
                    class="inline-flex h-[20px] cursor-pointer items-center gap-1 rounded-[5px] px-1 font-medium text-attn-text hover:bg-hover-paper"
                  >
                    <StatusDot tone="attn" size={5} />
                    <span>{warn()}</span>
                  </button>
                </>
              )}
            </Show>
          </div>
        </Show>

        {/* Subagent Tree Rows (agy-zh-pack style ├ / └ tree when child agents are active) */}
        <Show when={!isCompact() && snapshot().subagents.length > 0}>
          <div class="flex flex-col gap-0.5 pl-1 text-[11.5px]">
            <For each={snapshot().subagents}>
              {(agent, idx) => {
                const isLast = () => idx() === snapshot().subagents.length - 1
                return (
                  <button
                    type="button"
                    data-testid={`statusline-subagent-${agent.id}`}
                    onClick={() => props.onOpenAgentsTab?.()}
                    class="flex h-[18px] w-fit max-w-full cursor-pointer items-center gap-1.5 rounded-[4px] px-1 text-left transition-colors hover:bg-hover-paper"
                  >
                    <span class="font-mono text-edge">{isLast() ? '└' : '├'}</span>
                    <Icon name="agents" size={11} class="text-hud-quota" />
                    <span class="max-w-[180px] truncate font-medium text-hud-quota">
                      {agent.label}
                    </span>
                    <Show when={agent.model}>
                      {(m) => (
                        <>
                          <Sep always />
                          <span class="truncate text-hud-model">{m()}</span>
                        </>
                      )}
                    </Show>
                    <Sep always />
                    <span
                      class={
                        agent.running
                          ? 'inline-flex items-center gap-1 font-medium text-hud-cache'
                          : agent.failed
                            ? 'text-bad'
                            : 'text-muted'
                      }
                    >
                      <Show when={agent.running}>
                        <StatusDot tone="running" size={5} />
                      </Show>
                      <span>{agent.statusLabel}</span>
                    </span>
                  </button>
                )
              }}
            </For>
          </div>
        </Show>
      </section>
    </Show>
  )
}
