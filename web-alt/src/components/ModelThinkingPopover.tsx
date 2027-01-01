import { bi } from '../theme/i18n.ts'
import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import { type MinarController, type ProviderStatus, parseExplicitModel } from '../kernel/store.ts'
import { providerModels, shortModelLabel } from '../protocol/features/models/modelLabels.ts'
import { autoThinkingReason, displayTarget, normalizeTarget, providerAvailability, restoreThinking, sessionThinkingChoices } from '../protocol/features/providers/providerStatus.ts'
import { explainError } from '../protocol/lib/errors.ts'
import type { AutoTierSelection, ModelPoolItem, ThinkingLevel, Tier } from '../protocol/types.ts'
import { THINKING_LABELS_SHORT, TIER_SHORT_LABELS, thinkingLabelShortZh } from '../theme/copy.ts'
import { Icon } from './Icon.tsx'
import {
  EmptyNote,
  IconBtn,
  PopoverBox,
  SegmentedControl,
  type SegmentedOption,
  StatusDot,
  type StatusTone,
  WithTooltip,
} from './Primitives.tsx'

export interface ModelThinkingPopoverProps {
  readonly controller: MinarController
  readonly sessionId: string
  readonly disabled?: boolean
  /** The picker remains inspectable while a turn runs; only changes are locked. */
  readonly running?: boolean
  readonly onOpenModelsSettings?: () => void
}

type ThinkingSegmentId = ThinkingLevel | ''

const THINKING_SEGMENTS: readonly SegmentedOption<ThinkingSegmentId>[] = [
  { id: 'off', name: THINKING_LABELS_SHORT.off },
  { id: 'low', name: THINKING_LABELS_SHORT.low },
  { id: 'medium', name: THINKING_LABELS_SHORT.medium },
  { id: 'high', name: THINKING_LABELS_SHORT.high },
  { id: 'xhigh', name: THINKING_LABELS_SHORT.xhigh },
  { id: 'max', name: THINKING_LABELS_SHORT.max },
  { id: 'persistent', name: '∞ Persistent' },
]

const TIER_SEGMENTS: readonly SegmentedOption<Tier>[] = [
  { id: 'low', name: TIER_SHORT_LABELS.low },
  { id: 'med', name: TIER_SHORT_LABELS.med },
  { id: 'high', name: TIER_SHORT_LABELS.high },
  { id: 'xhigh', name: TIER_SHORT_LABELS.xhigh },
]

function titleCaseToken(token: string): string {
  if (!token || /^\d/.test(token)) return token
  return token[0].toUpperCase() + token.slice(1)
}

function formatCompactModelName(rawLabel: string): string {
  const trimmed = rawLabel.trim()
  if (!trimmed) return ''
  const withoutClaudeSpace = trimmed.replace(/^claude\s+/i, '')
  if (withoutClaudeSpace.includes(' ')) return withoutClaudeSpace
  const stripped = withoutClaudeSpace.replace(/^claude[-_]/i, '')
  const gptMatch = stripped.match(/^gpt[-_](.+)$/i)
  if (gptMatch) {
    const parts = gptMatch[1].split(/[-_]+/).filter(Boolean)
    if (parts.length === 0) return 'GPT'
    const [head, ...rest] = parts
    return rest.length === 0 ? `GPT-${head}` : `GPT-${head} ${rest.map(titleCaseToken).join(' ')}`
  }
  if (stripped.includes('-') || stripped.includes('_')) {
    return stripped.split(/[-_]+/).filter(Boolean).map(titleCaseToken).join(' ')
  }
  return stripped
}

function toThinkingSegment(level: ThinkingLevel | undefined): ThinkingSegmentId {
  switch (level) {
    case 'off':
    case 'low':
    case 'medium':
    case 'high':
    case 'xhigh':
    case 'max':
    case 'persistent':
      return level
    default:
      return ''
  }
}

function providerDotTone(provider: ProviderStatus | undefined): StatusTone {
  const availability = providerAvailability(provider)
  if (availability === 'ready') return 'ok'
  if (availability === 'checking') return 'running'
  if (availability === 'unavailable') return 'bad'
  return 'muted'
}

interface ProviderModelGroup {
  readonly providerId: string
  readonly provider: ProviderStatus | undefined
  readonly available: boolean
  readonly models: readonly string[]
}

function collectExtraPoolGroups(
  pool: readonly ModelPoolItem[],
  seenProviders: ReadonlySet<string>,
): ProviderModelGroup[] {
  const extraByProvider = new Map<string, string[]>()
  for (const item of pool) {
    if (item.enabled === false || seenProviders.has(item.provider_id)) continue
    const list = extraByProvider.get(item.provider_id) ?? []
    if (!list.includes(item.model_id)) {
      list.push(item.model_id)
      extraByProvider.set(item.provider_id, list)
    }
  }
  return [...extraByProvider.entries()].map(([providerId, models]) => ({
    providerId,
    provider: undefined,
    available: false,
    models,
  }))
}

export function ModelThinkingPopover(props: ModelThinkingPopoverProps): JSX.Element {
  const [open, setOpen] = createSignal(false)
  const [searchQuery, setSearchQuery] = createSignal('')
  const [updating, setUpdating] = createSignal(false)
  const [checkingProviderId, setCheckingProviderId] = createSignal<string | null>(null)
  const [actionError, setActionError] = createSignal<string | null>(null)

  const session = createMemo(() => props.controller.store.session(props.sessionId))
  const meta = createMemo(() => session().meta())
  const isDisabled = createMemo(() => Boolean(props.disabled) || meta().archived ||
    !props.controller.canCall('session.update', 'send'))
  const changeDisabled = createMemo(() => isDisabled() || Boolean(props.running) || updating())

  const poolList = createMemo<ModelPoolItem[]>(() => [...props.controller.store.availableModels()])
  const providerList = createMemo(() => props.controller.providers())

  const resolvedTarget = createMemo(() => {
    const m = meta()
    const explicit = parseExplicitModel(m.explicitModel)
    if (explicit) {
      return {
        providerId: explicit.provider_id,
        modelId: explicit.model_id,
        defaultThinking: m.thinking,
      }
    }
    const tierBinding = props.controller.store.tiers().find((item) => item.tier === m.baselineTier)
    if (tierBinding?.primary.model_id) {
      const primary = providerList().find((p) => p.provider_id === tierBinding.primary.provider_id)
      const fallback = providerList().find((p) => p.provider_id === tierBinding.fallback?.provider_id)
      const target =
        (providerAvailability(primary) === 'unavailable' || (!primary && providerList().length > 0)) &&
        tierBinding.fallback && providerAvailability(fallback) === 'ready'
          ? tierBinding.fallback : tierBinding.primary
      return {
        providerId: target.provider_id,
        modelId: target.model_id,
        defaultThinking: m.thinking ?? target.default_thinking,
      }
    }
    if (m.model) {
      const parsed = parseExplicitModel(m.model)
      if (parsed) {
        return {
          providerId: parsed.provider_id,
          modelId: parsed.model_id,
          defaultThinking: m.thinking,
        }
      }
      const match = poolList().find((item) => item.model_id === m.model)
      return {
        providerId: match?.provider_id,
        modelId: m.model,
        defaultThinking: m.thinking ?? match?.default_thinking,
      }
    }
    return { providerId: undefined, modelId: '', defaultThinking: m.thinking }
  })

  const currentProvider = createMemo(() => {
    const pid = resolvedTarget().providerId
    return pid ? providerList().find((p) => p.provider_id === pid) : undefined
  })

  const autoTierEnabled = createMemo(() => Boolean(props.controller.decisionSettings()?.auto_tier))
  const tierAutoMode = createMemo(() => autoTierEnabled() && props.controller.decisionSettings()?.auto_tier_mode === 'tier')
  const effortAutoMode = createMemo(() => autoTierEnabled() && !tierAutoMode())
  const displaySelection = createMemo(() => {
    const target = resolvedTarget()
    return displayTarget({ provider_id: target.providerId ?? '', model_id: target.modelId,
      default_thinking: target.defaultThinking ?? 'medium' }, currentProvider())
  })
  const supportedLevels = createMemo(() => sessionThinkingChoices(currentProvider(), displaySelection().model_id, poolList()))
  const thinkingSegments = createMemo(() => THINKING_SEGMENTS.filter((item) => item.id !== '' && supportedLevels().includes(item.id)))
  const tierSegments = createMemo(() => TIER_SEGMENTS.filter((item) =>
    props.controller.store.tiers().some((tier) => tier.tier === item.id)))
  const tierReady = (id: Tier) => {
    const binding = props.controller.store.tiers().find((t) => t.tier === id)
    if (!binding) return false
    const primary = providerList().find((p) => p.provider_id === binding.primary.provider_id)
    const fallback = providerList().find((p) => p.provider_id === binding.fallback?.provider_id)
    return providerAvailability(primary) === 'ready' ||
      ((providerAvailability(primary) === 'unavailable' || (!primary && providerList().length > 0)) &&
        Boolean(binding.fallback) && providerAvailability(fallback) === 'ready')
  }

  const currentAutoSelection = createMemo<AutoTierSelection>(() => {
    const m = meta()
    return (
      m.autoTierSelection ?? {
        tier_auto: false,
        effort_auto: false,
        baseline_tier: m.baselineTier,
        baseline_effort: m.thinking ?? 'medium',
      }
    )
  })

  const isEffortAuto = createMemo(() => effortAutoMode() && currentAutoSelection().effort_auto)
  const isTierAuto = createMemo(() => tierAutoMode() && currentAutoSelection().tier_auto)
  const disableAutoEffort = createMemo(() =>
    displaySelection().default_thinking === 'persistent' ||
    !!autoThinkingReason(currentProvider(), displaySelection().model_id, poolList()))
  const effectiveThinking = createMemo<ThinkingLevel>(
    () => displaySelection().default_thinking,
  )

  const triggerParts = createMemo(() => {
    const target = resolvedTarget()
    if (!target.modelId) return { model: bi("no model chosen", "未选模型"), effort: '' }
    const rawName = shortModelLabel(
      displaySelection().model_id,
      poolList(),
      target.providerId,
      currentProvider(),
    )
    const modelName = formatCompactModelName(rawName) || rawName
    const effort = isEffortAuto() ? bi("Auto", "自动") : thinkingLabelShortZh(effectiveThinking())
    return { model: modelName, effort }
  })

  const triggerLabel = createMemo(() => {
    const parts = triggerParts()
    return parts.effort ? `${parts.model} (${parts.effort})` : parts.model
  })

  const allGroups = createMemo<readonly ProviderModelGroup[]>(() => {
    const pool = poolList()
    const providers = providerList()
    const target = resolvedTarget()
    const groups: ProviderModelGroup[] = []
    const seenProviders = new Set<string>()

    for (const provider of providers) {
      seenProviders.add(provider.provider_id)
      let models = providerModels(provider, pool.length > 0 ? pool : undefined)
      if (
        provider.provider_id === target.providerId &&
        target.modelId &&
        !models.includes(target.modelId)
      ) {
        models = [target.modelId, ...models]
      }
      if (models.length > 0) {
        groups.push({
          providerId: provider.provider_id,
          provider,
          available: provider.available,
          models,
        })
      }
    }

    return [...groups, ...collectExtraPoolGroups(pool, seenProviders)]
  })

  const totalModelCount = createMemo(() =>
    allGroups().reduce((acc, group) => acc + group.models.length, 0),
  )

  const filteredGroups = createMemo<readonly ProviderModelGroup[]>(() => {
    const q = searchQuery().trim().toLowerCase()
    const groups = allGroups()
    if (!q) return groups
    const pool = poolList()
    const out: ProviderModelGroup[] = []
    for (const group of groups) {
      const matched = group.models.filter((modelId) => {
        const label = shortModelLabel(modelId, pool, group.providerId, group.provider)
        return (
          modelId.toLowerCase().includes(q) ||
          label.toLowerCase().includes(q) ||
          group.providerId.toLowerCase().includes(q)
        )
      })
      if (matched.length > 0) out.push({ ...group, models: matched })
    }
    return out
  })

  const applySessionUpdate = async (patch: Record<string, unknown>): Promise<void> => {
    if (changeDisabled()) return
    setUpdating(true)
    setActionError(null)
    try {
      await props.controller.updateSession(props.sessionId, patch)
    } catch (err) {
      setActionError(explainError(err))
    } finally {
      setUpdating(false)
    }
  }

  const handleSelectThinking = (level: ThinkingSegmentId): void => {
    if (!level || !currentProvider()?.available || !supportedLevels().includes(level)) return
    const autoSel = currentAutoSelection()
    const displayed = displaySelection()
    void applySessionUpdate({
      ...(level === 'persistent' || displayed.model_id !== resolvedTarget().modelId
        ? { explicit_model: `${displayed.provider_id}/${displayed.model_id}` } : {}),
      thinking: level,
      auto_tier_selection: { ...autoSel, effort_auto: false, tier_auto: false, baseline_effort: level },
    })
  }

  const handleCheckProvider = async (providerId: string): Promise<void> => {
    if (checkingProviderId() === providerId) return
    setCheckingProviderId(providerId)
    setActionError(null)
    try {
      await props.controller.checkProvider(providerId)
    } catch (err) {
      setActionError(explainError(err))
    } finally {
      if (checkingProviderId() === providerId) setCheckingProviderId(null)
    }
  }

  return (
    <PopoverBox
      open={!isDisabled() && open()}
      onOpenChange={(next) => {
        if (isDisabled()) return
        setOpen(next)
        if (next) {
          if (
            props.controller.providers().length === 0 &&
            props.controller.store.connection().status === 'connected'
          ) {
            void props.controller.refreshProviders().catch(() => undefined)
          }
        } else {
          setSearchQuery('')
          setActionError(null)
        }
      }}
      placement="top-end"
      width={368}
      contentClass="composer-model-popover flex flex-col gap-3 p-3"
      trigger={
        <WithTooltip text={open() ? undefined : bi("Model and reasoning effort", "模型与推理深度")}>
          <button
            type="button"
            data-testid="model-thinking-trigger"
            aria-label={bi(`Model and reasoning effort: ${triggerLabel()}`, `模型与推理深度：${triggerLabel()}`)}
            aria-expanded={open()}
            disabled={isDisabled()}
            class={`composer-model-trigger inline-flex h-7 max-w-[172px] min-w-0 cursor-pointer items-center gap-1.5 rounded-[8px] px-2 text-[12px] font-medium transition-colors disabled:cursor-default disabled:opacity-45 sm:max-w-[240px] ${
              open()
                ? 'bg-press-raised text-title'
                : 'text-ink hover:bg-hover-raised hover:text-title'
            }`}
          >
            <span class="truncate">{triggerParts().model}</span>
            <Show when={triggerParts().effort}>
              {(eff) => (
                <span class="shrink-0 text-[11px] font-normal text-muted">
                  {eff()}
                </span>
              )}
            </Show>
            <Icon name="down" size={11} class="shrink-0 text-muted" />
          </button>
        </WithTooltip>
      }
    >
      <Show when={props.running}>
        <p data-testid="model-picker-running-note" class="rounded-[6px] bg-hover-paper px-2 py-1.5 text-[11px] text-muted">{bi("A turn is running. Change model and effort when it ends.", "本轮运行中，结束后可更改模型与思考档位。")}</p>
      </Show>
      {/* Section 1: Available Models */}
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">{bi("Available models", "可用模型")}</span>
          <Show when={props.onOpenModelsSettings}>
            <button
              type="button"
              data-testid="model-thinking-manage"
              onClick={() => {
                setOpen(false)
                props.onOpenModelsSettings?.()
              }}
              class="cursor-pointer rounded-[5px] px-1.5 py-0.5 text-[11px] font-medium text-accent transition-colors hover:bg-hover-raised"
            >
              {bi("Manage models", "管理模型")}
            </button>
          </Show>
        </div>

        <Show when={totalModelCount() > 8}>
          <input
            type="text"
            data-testid="model-thinking-search"
            value={searchQuery()}
            onInput={(e) => setSearchQuery(e.currentTarget.value)}
            placeholder={bi("Filter models…", "筛选模型…")}
            class="h-7 rounded-[6px] border border-edge bg-paper px-2.5 text-[12px] text-title placeholder:text-muted focus:border-accent"
          />
        </Show>

        <Show
          when={filteredGroups().length > 0}
          fallback={
            <EmptyNote label={searchQuery().trim() ? bi("No matching models", "无匹配模型") : bi("No available models", "暂无可用模型")} class="py-3" />
          }
        >
          <div class="flex max-h-[210px] flex-col gap-2 overflow-y-auto">
            <For each={filteredGroups()}>
              {(group) => (
                <div class="flex flex-col gap-0.5">
                  <div class="flex items-center justify-between gap-1.5 px-1.5 py-0.5">
                    <span class="flex min-w-0 items-center gap-1.5 text-[11px] font-medium text-muted">
                      <StatusDot tone={providerDotTone(group.provider)} size={6} />
                      <span class="truncate">{group.providerId}</span>
                    </span>
                    <IconBtn
                      iconName="refresh"
                      iconSize={12}
                      size="sm"
                      surface="raised"
                      testID={`provider-refresh-${group.providerId}`}
                      tooltip={bi("Check provider", "检测服务商")}
                      accessibilityLabel={bi(`Check provider ${group.providerId}`, `检测服务商 ${group.providerId}`)}
                      disabled={checkingProviderId() === group.providerId}
                      onPress={() => void handleCheckProvider(group.providerId)}
                      class="h-[22px] w-[22px]"
                    />
                  </div>
                  <div role="listbox" class="flex flex-col gap-0.5">
                    <For each={group.models}>
                      {(modelId) => {
                        const selected = (): boolean =>
                          resolvedTarget().providerId === group.providerId &&
                          displaySelection().model_id === modelId
                        const rowDisabled = (): boolean => changeDisabled() || !group.available
                        const label = (): string =>
                          shortModelLabel(modelId, poolList(), group.providerId, group.provider)
                        return (
                          <button
                            type="button"
                            role="option"
                            aria-selected={selected()}
                            data-testid={`model-option-${group.providerId}-${modelId}`}
                            disabled={rowDisabled()}
                            onClick={() => {
                              const key = `${group.providerId}/${modelId}`
                              const defaultThinking = poolList().find((m) => m.provider_id === group.providerId &&
                                m.model_id === modelId)?.default_thinking ?? 'medium'
                              const picked = normalizeTarget({ provider_id: group.providerId, model_id: modelId,
                                default_thinking: defaultThinking }, group.provider, poolList())
                              const remembered = props.controller.store.getRawSession(props.sessionId)?.thinkingByModel?.[key]
                              const restored = restoreThinking(picked, remembered, group.provider, poolList())
                              void applySessionUpdate({
                                explicit_model: key,
                                thinking: restored.default_thinking,
                                auto_tier_selection: { ...currentAutoSelection(), effort_auto: false, tier_auto: false,
                                  baseline_effort: restored.default_thinking },
                              })
                            }}
                            class={`flex h-7 w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2 text-left text-[13px] transition-colors disabled:cursor-default disabled:opacity-45 ${
                              selected()
                                ? 'bg-hover-raised font-medium text-title'
                                : 'text-ink hover:bg-hover-raised hover:text-title'
                            }`}
                          >
                            <span class="truncate">{label()}</span>
                            <Show when={selected()}>
                              <Icon name="check" size={13} class="text-accent" />
                            </Show>
                          </button>
                        )
                      }}
                    </For>
                  </div>
                </div>
              )}
            </For>
          </div>
        </Show>
      </div>

      <div class="h-px bg-line" />

      {/* Section 2: Reasoning Effort */}
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">{bi("Reasoning effort", "推理深度")}</span>
          <Show when={effortAutoMode()}>
            <button
              type="button"
              data-testid="thinking-auto-chip"
              aria-pressed={isEffortAuto()}
              disabled={changeDisabled() || disableAutoEffort()}
              title={autoThinkingReason(currentProvider(), displaySelection().model_id, poolList()) ?? undefined}
              onClick={() => {
                const autoSel = currentAutoSelection()
                void applySessionUpdate({
                  auto_tier_selection: { ...autoSel, tier_auto: false, effort_auto: !autoSel.effort_auto },
                })
              }}
              class={`inline-flex h-5 cursor-pointer items-center gap-1 rounded-full border px-2 text-[11px] font-medium transition-colors ${
                isEffortAuto()
                  ? 'border-accent bg-picked text-title'
                  : 'border-edge text-muted hover:bg-hover-raised'
              }`}
            >
              <Show when={isEffortAuto()}>
                <span class="h-1.5 w-1.5 rounded-full bg-accent" />
              </Show>
              <span>{bi("Auto", "自动")}</span>
            </button>
          </Show>
        </div>
        <SegmentedControl
          options={thinkingSegments()}
          disabled={changeDisabled() || !currentProvider()?.available}
          value={isEffortAuto() ? '' : toThinkingSegment(effectiveThinking())}
          onChange={handleSelectThinking}
          testIDPrefix="thinking-level"
          class="composer-effort-segment"
          size="sm"
        />
        <Show when={!supportedLevels().includes(effectiveThinking())}>
          <p class="text-[11px] text-muted">{bi("The current model does not support the saved reasoning effort.", "当前模型不支持已保存的推理深度")} {thinkingLabelShortZh(effectiveThinking())}。</p>
        </Show>
      </div>

      {/* Section 3: Baseline Tier */}
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">{bi("Model tier", "模型档位")}</span>
          <Show when={tierAutoMode()}>
            <button type="button" data-testid="tier-auto-chip" aria-pressed={isTierAuto()}
              disabled={changeDisabled() || effectiveThinking() === 'persistent'}
              onClick={() => void applySessionUpdate({ auto_tier_selection: {
                ...currentAutoSelection(), tier_auto: true, effort_auto: false,
              } })}
              class={`inline-flex h-5 cursor-pointer items-center gap-1 rounded-full border px-2 text-[11px] font-medium transition-colors ${isTierAuto() ? 'border-accent bg-picked text-title' : 'border-edge text-muted hover:bg-hover-raised'}`}>
              {bi("Auto", "自动")}
            </button>
          </Show>
        </div>
        <SegmentedControl
          options={tierSegments().map((item) => ({ ...item, disabled: !tierReady(item.id) }))}
          value={meta().baselineTier}
          disabled={changeDisabled()}
          onChange={(tier) => {
            if (!tierReady(tier)) return
            void applySessionUpdate({
              baseline_tier: tier, explicit_model: null, thinking: null,
              auto_tier_selection: { ...currentAutoSelection(), baseline_tier: tier,
                tier_auto: false, effort_auto: false },
            })
          }}
          testIDPrefix="baseline-tier"
          class="composer-tier-segment"
          size="sm"
        />
      </div>

      <Show when={isTierAuto() || isEffortAuto()}>
        <div class="flex flex-col gap-1.5 border-t border-line pt-2">
          <span class="text-[12px] font-medium text-muted">{bi("Auto-selection baseline", "自动选择基准")}</span>
          <Show when={isTierAuto()} fallback={
            <SegmentedControl
              options={THINKING_SEGMENTS.filter((item) => item.id !== '' && item.id !== 'persistent')}
              value={currentAutoSelection().baseline_effort}
              disabled={changeDisabled()}
              onChange={(level) => {
                if (!level || level === 'persistent') return
                void applySessionUpdate({ auto_tier_selection: { ...currentAutoSelection(), baseline_effort: level } })
              }}
              testIDPrefix="auto-baseline-effort" class="composer-effort-segment" size="sm"
            />
          }>
            <SegmentedControl options={TIER_SEGMENTS.filter((item) => item.id !== 'xhigh')}
              value={currentAutoSelection().baseline_tier}
              disabled={changeDisabled()}
              onChange={(tier) => void applySessionUpdate({ auto_tier_selection: {
                ...currentAutoSelection(), baseline_tier: tier,
              } })}
              testIDPrefix="auto-baseline-tier" class="composer-tier-segment" size="sm"
            />
          </Show>
        </div>
      </Show>
      <Show when={actionError()}>{(msg) => <div class="text-[11px] text-bad">{msg()}</div>}</Show>
    </PopoverBox>
  )
}
