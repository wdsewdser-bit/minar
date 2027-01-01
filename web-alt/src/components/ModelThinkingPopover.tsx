import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import { type MinarController, type ProviderStatus, parseExplicitModel } from '../kernel/store.ts'
import { providerModels, shortModelLabel } from '../protocol/features/models/modelLabels.ts'
import { providerAvailability } from '../protocol/features/providers/providerStatus.ts'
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
  readonly onOpenModelsSettings?: () => void
}

type ThinkingSegmentId = 'off' | 'low' | 'medium' | 'high' | 'xhigh' | 'max' | ''

const THINKING_SEGMENTS: readonly SegmentedOption<ThinkingSegmentId>[] = [
  { id: 'off', name: THINKING_LABELS_SHORT.off },
  { id: 'low', name: THINKING_LABELS_SHORT.low },
  { id: 'medium', name: THINKING_LABELS_SHORT.medium },
  { id: 'high', name: THINKING_LABELS_SHORT.high },
  { id: 'xhigh', name: THINKING_LABELS_SHORT.xhigh },
  { id: 'max', name: THINKING_LABELS_SHORT.max },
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
    available: true,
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
  const isDisabled = createMemo(() => Boolean(props.disabled) || meta().archived)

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
      return {
        providerId: tierBinding.primary.provider_id,
        modelId: tierBinding.primary.model_id,
        defaultThinking: m.thinking ?? tierBinding.primary.default_thinking,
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

  const isEffortAuto = createMemo(() => autoTierEnabled() && currentAutoSelection().effort_auto)
  const effectiveThinking = createMemo<ThinkingLevel>(
    () => resolvedTarget().defaultThinking ?? 'medium',
  )

  const triggerParts = createMemo(() => {
    const target = resolvedTarget()
    if (!target.modelId) return { model: '未选模型', effort: '' }
    const rawName = shortModelLabel(
      target.modelId,
      poolList(),
      target.providerId,
      currentProvider(),
    )
    const modelName = formatCompactModelName(rawName) || rawName
    const effort = isEffortAuto() ? '自动' : thinkingLabelShortZh(effectiveThinking())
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
    if (updating() || isDisabled()) return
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
    if (!level) return
    const autoSel = currentAutoSelection()
    void applySessionUpdate({
      thinking: level,
      ...(autoSel.effort_auto ? { auto_tier_selection: { ...autoSel, effort_auto: false } } : {}),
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
      contentClass="flex flex-col gap-3 p-3"
      trigger={
        <WithTooltip text={open() ? undefined : '模型与推理深度'}>
          <button
            type="button"
            data-testid="model-thinking-trigger"
            aria-label={`模型与推理深度：${triggerLabel()}`}
            aria-expanded={open()}
            disabled={isDisabled()}
            class={`inline-flex h-7 max-w-[172px] min-w-0 cursor-pointer items-center gap-1.5 rounded-[8px] px-2 text-[12px] font-medium transition-colors disabled:cursor-default disabled:opacity-45 sm:max-w-[240px] ${
              open()
                ? 'bg-press-raised text-title'
                : 'text-ink hover:bg-hover-raised hover:text-title'
            }`}
          >
            <span class="truncate">{triggerParts().model}</span>
            <Show when={triggerParts().effort}>
              {(eff) => (
                <span class="hidden shrink-0 text-[11px] font-normal text-muted sm:inline">
                  {eff()}
                </span>
              )}
            </Show>
            <Icon name="down" size={11} class="shrink-0 text-muted" />
          </button>
        </WithTooltip>
      }
    >
      {/* Section 1: Available Models */}
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">可用模型</span>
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
              管理模型
            </button>
          </Show>
        </div>

        <Show when={totalModelCount() > 8}>
          <input
            type="text"
            data-testid="model-thinking-search"
            value={searchQuery()}
            onInput={(e) => setSearchQuery(e.currentTarget.value)}
            placeholder="筛选模型…"
            class="h-7 rounded-[6px] border border-edge bg-paper px-2.5 text-[12px] text-title placeholder:text-muted focus:border-accent"
          />
        </Show>

        <Show
          when={filteredGroups().length > 0}
          fallback={
            <EmptyNote label={searchQuery().trim() ? '无匹配模型' : '暂无可用模型'} class="py-3" />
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
                      tooltip="检测服务商"
                      accessibilityLabel={`检测服务商 ${group.providerId}`}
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
                          resolvedTarget().modelId === modelId
                        const rowDisabled = (): boolean => updating() || !group.available
                        const label = (): string =>
                          shortModelLabel(modelId, poolList(), group.providerId, group.provider)
                        return (
                          <button
                            type="button"
                            role="option"
                            aria-selected={selected()}
                            data-testid={`model-option-${group.providerId}-${modelId}`}
                            disabled={rowDisabled()}
                            onClick={() =>
                              void applySessionUpdate({
                                explicit_model: `${group.providerId}/${modelId}`,
                              })
                            }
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
          <span class="text-[12px] font-medium text-muted">推理深度</span>
          <Show when={autoTierEnabled()}>
            <button
              type="button"
              data-testid="thinking-auto-chip"
              aria-pressed={isEffortAuto()}
              onClick={() => {
                const autoSel = currentAutoSelection()
                void applySessionUpdate({
                  auto_tier_selection: { ...autoSel, effort_auto: !autoSel.effort_auto },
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
              <span>自动</span>
            </button>
          </Show>
        </div>
        <SegmentedControl
          options={THINKING_SEGMENTS}
          value={isEffortAuto() ? '' : toThinkingSegment(effectiveThinking())}
          onChange={handleSelectThinking}
          testIDPrefix="thinking-level"
          size="sm"
        />
      </div>

      {/* Section 3: Baseline Tier */}
      <div class="flex flex-col gap-1.5">
        <span class="text-[12px] font-medium text-muted">模型档位</span>
        <SegmentedControl
          options={TIER_SEGMENTS}
          value={meta().baselineTier}
          onChange={(tier) =>
            void applySessionUpdate({
              baseline_tier: tier,
              ...(meta().explicitModel ? { explicit_model: null, thinking: null } : {}),
            })
          }
          testIDPrefix="baseline-tier"
          size="sm"
        />
      </div>

      <Show when={actionError()}>{(msg) => <div class="text-[11px] text-bad">{msg()}</div>}</Show>
    </PopoverBox>
  )
}
