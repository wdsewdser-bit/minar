import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { DeviceRow, PairInfo, ProviderStatus } from '../../kernel/store.ts'
import { providerAvailability } from '../../protocol/features/providers/providerStatus.ts'
import type {
  ClaudeChannel,
  FeaturePreset,
  ModelPoolItem,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  UltraDefaultTiers,
  UltraRole,
} from '../../protocol/types.ts'
import { Icon } from '../Icon.tsx'
import {
  Badge,
  Btn,
  CompactSelect,
  EmptyNote,
  ErrorAlert,
  SegmentedControl,
  SettingCard,
  SettingRow,
  StatusDot,
  ToggleSwitch,
} from '../Primitives.tsx'
import {
  ALL_THINKING_LEVELS,
  CLAUDE_CHANNEL_OPTIONS,
  describeScopes,
  errorMessage,
  formatBytes,
  formatPairCode,
  PRESET_ITEMS,
  PROVIDER_KIND_OPTIONS,
  type SettingsSectionProps,
  THINKING_LABELS,
  TIER_LABELS,
  TIER_ORDER,
  ULTRA_ROLES,
} from './types.ts'

// ── 1. PresetsSection ────────────────────────────────────────────────────────

export function PresetsSection(props: SettingsSectionProps): JSX.Element {
  const [busyPreset, setBusyPreset] = createSignal<FeaturePreset | null>(null)
  const [error, setError] = createSignal<string | null>(null)
  const activePreset = () => props.controller.store.activePreset()
  const health = () => props.controller.systemHealth()

  const applyPreset = async (preset: FeaturePreset): Promise<void> => {
    if (busyPreset() !== null) return
    setBusyPreset(preset)
    setError(null)
    try {
      await props.controller.saveFeatures({ scope: 'machine', preset })
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyPreset(null)
    }
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <section class="flex flex-col gap-2">
        <h3 class="m-0 px-0.5 text-[12px] font-medium text-muted">运行预设</h3>
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
          <For each={PRESET_ITEMS}>
            {(item) => {
              const selected = (): boolean => activePreset() === item.id
              return (
                <button
                  type="button"
                  data-testid={`preset-card-${item.id}`}
                  disabled={busyPreset() !== null}
                  onClick={() => void applyPreset(item.id)}
                  class={`flex cursor-pointer flex-col gap-2 rounded-[var(--ui-radius-card)] border p-3.5 text-left transition-colors disabled:opacity-55 ${
                    selected()
                      ? 'border-accent bg-picked'
                      : 'border-line bg-paper hover:border-edge hover:bg-hover-paper'
                  }`}
                >
                  <div class="flex items-center justify-between gap-2">
                    <span class="text-[14px] font-semibold text-title">{item.name}</span>
                    <Show when={selected()}>
                      <Icon name="check" size={14} class="text-accent" />
                    </Show>
                  </div>
                  <div class="flex flex-wrap gap-1">
                    <For each={item.tags}>
                      {(tag) => <Badge label={tag} tone={selected() ? 'ok' : 'neutral'} />}
                    </For>
                  </div>
                </button>
              )
            }}
          </For>
        </div>
      </section>

      <Show when={health()}>
        {(h) => (
          <SettingCard
            title="服务器与磁盘"
            headerRight={
              <Btn
                iconName="refresh"
                label="刷新"
                size="sm"
                variant="ghost"
                surface="paper"
                onPress={() => void props.controller.refreshSystemHealth().catch(() => undefined)}
              />
            }
          >
            <SettingRow label="服务状态">
              <Badge label={h().ok ? '正常' : '异常'} tone={h().ok ? 'ok' : 'bad'} />
            </SettingRow>
            <Show when={h().database?.db_bytes !== undefined}>
              <SettingRow label="数据库体积" divider>
                <span class="font-mono text-[12px] text-title tabular-nums">
                  {formatBytes(h().database?.db_bytes)}
                </span>
              </SettingRow>
            </Show>
            <Show when={h().backend_commit}>
              <SettingRow label="服务端版本" divider>
                <span class="font-mono text-[12px] text-muted">
                  {(h().backend_commit ?? '').slice(0, 10)}
                </span>
              </SettingRow>
            </Show>
          </SettingCard>
        )}
      </Show>
    </div>
  )
}

// ── 2. TiersSection ──────────────────────────────────────────────────────────

export function TiersSection(props: SettingsSectionProps): JSX.Element {
  const [models, setModels] = createSignal<readonly ModelPoolItem[]>([])
  const [busyKey, setBusyKey] = createSignal<string | null>(null)
  const [error, setError] = createSignal<string | null>(null)

  const loadModels = async (): Promise<void> => {
    if (props.controller.store.connection().status !== 'connected') return
    try {
      const res = await props.controller.listModels()
      setModels(res.items ?? [])
    } catch (err) {
      setError(errorMessage(err))
    }
  }

  createEffect(() => {
    if (props.controller.store.connection().status === 'connected') {
      void loadModels()
    }
  })

  const enabledPool = createMemo(() => {
    const list = models().length > 0 ? models() : props.controller.store.availableModels()
    return list.filter((m) => m.enabled !== false)
  })

  const modelOptions = createMemo(() =>
    enabledPool().map((m) => ({
      value: `${m.provider_id}/${m.model_id}`,
      label: `${m.provider_id} / ${m.display_name || m.model_id}`,
    })),
  )

  const thinkingOptions = ALL_THINKING_LEVELS.map((lvl) => ({
    value: lvl,
    label: THINKING_LABELS[lvl],
  }))

  const tierMap = createMemo(() => {
    const map = new Map<Tier, TierBindingInfo>()
    for (const item of props.controller.store.tiers()) map.set(item.tier, item)
    return map
  })

  const saveTierTarget = async (
    tier: Tier,
    providerModel: string,
    defaultThinking?: ThinkingLevel,
  ): Promise<void> => {
    const slash = providerModel.indexOf('/')
    if (slash <= 0) return
    const provider_id = providerModel.slice(0, slash)
    const model_id = providerModel.slice(slash + 1)
    const existing = tierMap().get(tier)
    setBusyKey(`tier:${tier}`)
    setError(null)
    try {
      await props.controller.saveTier({
        scope: 'machine',
        tier,
        primary: {
          provider_id,
          model_id,
          default_thinking: defaultThinking ?? existing?.primary.default_thinking ?? 'medium',
        },
        fallback: existing?.fallback ?? null,
      })
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  const tierChoiceOptions = TIER_ORDER.map((t) => ({ value: t, label: TIER_LABELS[t] }))

  const saveUltraRole = async (role: UltraRole, tier: Tier): Promise<void> => {
    const current: UltraDefaultTiers = props.controller.ultraDefaultTiers() ?? {
      main: 'xhigh',
      lead: 'high',
      one_shot: 'med',
      resident: 'med',
      review: 'high',
    }
    setBusyKey(`ultra:${role}`)
    setError(null)
    try {
      await props.controller.saveFeatures({
        scope: 'machine',
        ultra_default_tiers: { ...current, [role]: tier },
      })
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  const toggleModelEnabled = async (item: ModelPoolItem, enabled: boolean): Promise<void> => {
    setBusyKey(`model:${item.provider_id}/${item.model_id}`)
    setError(null)
    try {
      await props.controller.setModelEnabled({
        provider_id: item.provider_id,
        model_id: item.model_id,
        enabled,
      })
      await loadModels()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <SettingCard title="四档位模型" testID="settings-tiers-card">
        <For each={TIER_ORDER}>
          {(tier, idx) => {
            const binding = () => tierMap().get(tier)
            const currentVal = () =>
              binding() ? `${binding()?.primary.provider_id}/${binding()?.primary.model_id}` : ''
            const currentThinking = (): ThinkingLevel =>
              binding()?.primary.default_thinking ?? 'medium'
            return (
              <SettingRow label={TIER_LABELS[tier]} divider={idx() > 0}>
                <Show
                  when={modelOptions().length > 0}
                  fallback={<span class="text-[12px] text-muted">—</span>}
                >
                  <CompactSelect
                    options={modelOptions()}
                    value={currentVal()}
                    size="md"
                    width="md"
                    minMenuWidth={244}
                    testID={`tier-model-${tier}`}
                    accessibilityLabel={`${TIER_LABELS[tier]} 模型`}
                    disabled={busyKey() !== null}
                    onChange={(next) => void saveTierTarget(tier, next, currentThinking())}
                  />
                  <CompactSelect
                    options={thinkingOptions}
                    value={currentThinking()}
                    size="md"
                    width="xs"
                    minMenuWidth={112}
                    testID={`tier-thinking-${tier}`}
                    accessibilityLabel={`${TIER_LABELS[tier]} 思考深度`}
                    disabled={busyKey() !== null || !currentVal()}
                    onChange={(lvl) => void saveTierTarget(tier, currentVal(), lvl)}
                  />
                </Show>
              </SettingRow>
            )
          }}
        </For>
      </SettingCard>

      <SettingCard title="Ultra 角色默认档位" testID="settings-ultra-tiers-card">
        <For each={ULTRA_ROLES}>
          {([role, label], idx) => {
            const val = (): Tier => props.controller.ultraDefaultTiers()?.[role] ?? 'med'
            return (
              <SettingRow label={label} divider={idx() > 0}>
                <CompactSelect
                  options={tierChoiceOptions}
                  value={val()}
                  size="md"
                  width="sm"
                  minMenuWidth={148}
                  testID={`ultra-tier-${role}`}
                  accessibilityLabel={`${label} 默认档位`}
                  disabled={busyKey() !== null}
                  onChange={(next) => void saveUltraRole(role, next)}
                />
              </SettingRow>
            )
          }}
        </For>
      </SettingCard>

      <SettingCard title={`可用模型 ${models().length}`}>
        <Show
          when={models().length > 0}
          fallback={<EmptyNote label="暂无模型池数据" class="py-4" />}
        >
          <For each={models()}>
            {(item, idx) => (
              <SettingRow
                label={item.display_name || item.model_id}
                meta={`${item.provider_id} / ${item.model_id}`}
                divider={idx() > 0}
              >
                <ToggleSwitch
                  checked={item.enabled !== false}
                  disabled={busyKey() !== null}
                  accessibilityLabel={`启用 ${item.model_id}`}
                  onChange={(next) => void toggleModelEnabled(item, next)}
                />
              </SettingRow>
            )}
          </For>
        </Show>
      </SettingCard>
    </div>
  )
}

// ── 3. ProvidersSection ──────────────────────────────────────────────────────

export function ProvidersSection(props: SettingsSectionProps): JSX.Element {
  const [claudeChannel, setClaudeChannel] = createSignal<ClaudeChannel>('sdk')
  const [addOpen, setAddOpen] = createSignal(false)
  const [newId, setNewId] = createSignal('')
  const [newKind, setNewKind] =
    createSignal<(typeof PROVIDER_KIND_OPTIONS)[number]['value']>('chat_completions')
  const [newBaseUrl, setNewBaseUrl] = createSignal('')
  const [newApiKey, setNewApiKey] = createSignal('')
  const [busyKey, setBusyKey] = createSignal<string | null>(null)
  const [error, setError] = createSignal<string | null>(null)

  createEffect(() => {
    if (props.controller.store.connection().status !== 'connected') return
    void props.controller.refreshProviders().catch(() => undefined)
    void props.controller
      .loadClaudeChannel()
      .then(setClaudeChannel)
      .catch(() => undefined)
  })

  const handleCheck = async (providerId: string): Promise<void> => {
    setBusyKey(`check:${providerId}`)
    setError(null)
    try {
      await props.controller.checkProvider(providerId)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  const handleDelete = async (providerId: string): Promise<void> => {
    setBusyKey(`del:${providerId}`)
    setError(null)
    try {
      await props.controller.deleteProvider(providerId, false)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  const handleSaveNew = async (): Promise<void> => {
    const id = newId().trim()
    if (!id) {
      setError('请输入服务商 ID')
      return
    }
    setBusyKey('save-provider')
    setError(null)
    try {
      await props.controller.saveProvider({
        id,
        kind: newKind(),
        base_url: newBaseUrl().trim(),
        models: [],
        api_key_env: '',
        custom_models: [],
        ...(newApiKey().trim() ? { api_key: newApiKey().trim() } : {}),
      })
      setNewId('')
      setNewBaseUrl('')
      setNewApiKey('')
      setAddOpen(false)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyKey(null)
    }
  }

  const providerTone = (p: ProviderStatus) => {
    const a = providerAvailability(p)
    if (a === 'ready') return 'ok' as const
    if (a === 'checking') return 'running' as const
    if (a === 'unavailable') return 'bad' as const
    return 'muted' as const
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <SettingCard
        title="模型服务商"
        headerRight={
          <Btn
            iconName="plus"
            label={addOpen() ? '收起' : '添加服务商'}
            size="sm"
            variant="ghost"
            surface="paper"
            onPress={() => setAddOpen((v) => !v)}
          />
        }
      >
        <Show when={addOpen()}>
          <div class="flex flex-col gap-2 border-b border-line py-3">
            <div class="flex gap-2">
              <input
                type="text"
                value={newId()}
                onInput={(e) => setNewId(e.currentTarget.value)}
                placeholder="服务商 ID（如 deepseek）"
                class="h-8 min-w-0 flex-1 rounded-[7px] border border-edge bg-raised px-2.5 text-[12px] text-title placeholder:text-muted"
              />
              <CompactSelect
                options={PROVIDER_KIND_OPTIONS}
                value={newKind()}
                onChange={setNewKind}
                size="md"
                width="sm"
              />
            </div>
            <input
              type="text"
              value={newBaseUrl()}
              onInput={(e) => setNewBaseUrl(e.currentTarget.value)}
              placeholder="Base URL（可选）"
              class="h-8 rounded-[7px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title placeholder:text-muted"
            />
            <input
              type="password"
              value={newApiKey()}
              onInput={(e) => setNewApiKey(e.currentTarget.value)}
              placeholder="API Key"
              class="h-8 rounded-[7px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title placeholder:text-muted"
            />
            <div class="flex justify-end gap-1.5">
              <Btn label="取消" size="sm" variant="ghost" onPress={() => setAddOpen(false)} />
              <Btn
                label="保存"
                size="sm"
                variant="solid"
                disabled={busyKey() !== null}
                onPress={() => void handleSaveNew()}
              />
            </div>
          </div>
        </Show>

        <p class="py-2 text-[11px] text-muted">
          本界面支持基础服务商管理。高级账号池、完整自定义模型和服务商参数，请切回原版
          WebUI；现有服务端设置不会因切换界面丢失。
        </p>
        <Show
          when={props.controller.providers().length > 0}
          fallback={<EmptyNote label="暂无已配置服务商" class="py-4" />}
        >
          <For each={props.controller.providers()}>
            {(p, idx) => (
              <SettingRow
                label={p.provider_id}
                meta={`${p.kind}${p.reason ? ` — ${p.reason}` : ''}`}
                divider={idx() > 0}
              >
                <StatusDot tone={providerTone(p)} size={7} />
                <Btn
                  label={busyKey() === `check:${p.provider_id}` ? '检测中…' : '检测'}
                  size="sm"
                  variant="ghost"
                  disabled={busyKey() !== null}
                  onPress={() => void handleCheck(p.provider_id)}
                />
                <Show
                  when={
                    p.provider_id !== 'claude' &&
                    p.provider_id !== 'chatgpt' &&
                    p.provider_id !== 'agy'
                  }
                >
                  <Btn
                    label="删除"
                    size="sm"
                    variant="ghost"
                    disabled={busyKey() !== null}
                    onPress={() => void handleDelete(p.provider_id)}
                  />
                </Show>
              </SettingRow>
            )}
          </For>
        </Show>
      </SettingCard>

      <SettingCard title="Claude 通道">
        <SettingRow label="接入模式">
          <SegmentedControl
            options={CLAUDE_CHANNEL_OPTIONS}
            value={claudeChannel()}
            size="md"
            width="sm"
            onChange={async (next) => {
              setBusyKey('claude-channel')
              setError(null)
              try {
                const saved = await props.controller.saveClaudeChannel(next)
                setClaudeChannel(saved)
              } catch (err) {
                setError(errorMessage(err))
              } finally {
                setBusyKey(null)
              }
            }}
          />
        </SettingRow>
      </SettingCard>
    </div>
  )
}

// ── 4. DevicesSection ────────────────────────────────────────────────────────

export function DevicesSection(props: SettingsSectionProps): JSX.Element {
  const [devices, setDevices] = createSignal<readonly DeviceRow[]>([])
  const [pairInfo, setPairInfo] = createSignal<PairInfo | null>(null)
  const [pairLabel, setPairLabel] = createSignal('手机浏览器')
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)

  const loadDevices = async (): Promise<void> => {
    if (props.controller.store.connection().status !== 'connected') return
    try {
      setDevices(await props.controller.listDevices())
    } catch (err) {
      setError(errorMessage(err))
    }
  }

  createEffect(() => {
    if (props.controller.store.connection().status === 'connected') void loadDevices()
  })

  const handleCreatePair = async (): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      const info = await props.controller.createPair(pairLabel().trim() || 'web', [
        'read',
        'send',
        'approve',
      ])
      setPairInfo(info)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const handleRevoke = async (deviceId: string): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      await props.controller.revokeDevice(deviceId)
      await loadDevices()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const currentDevice = () => props.controller.store.connection().device

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <SettingCard title="本机设备">
        <SettingRow
          label={currentDevice()?.id ?? '当前浏览器'}
          meta={`权限：${describeScopes(currentDevice()?.scopes ?? [])}`}
        >
          <Btn
            iconName="logout"
            label="退出登录"
            size="sm"
            variant="bad"
            disabled={busy()}
            onPress={() => void props.controller.logout().catch((e) => setError(errorMessage(e)))}
          />
        </SettingRow>
      </SettingCard>

      <Show when={props.controller.canManage()}>
        <SettingCard title="生成设备配对码">
          <div class="flex flex-col gap-2.5 py-3">
            <div class="flex items-center gap-2">
              <input
                type="text"
                value={pairLabel()}
                onInput={(e) => setPairLabel(e.currentTarget.value)}
                placeholder="设备名称"
                class="h-8 min-w-0 flex-1 rounded-[7px] border border-edge bg-raised px-2.5 text-[12px] text-title"
              />
              <Btn
                label="生成配对码"
                size="sm"
                variant="solid"
                disabled={busy()}
                onPress={() => void handleCreatePair()}
              />
            </div>
            <Show when={pairInfo()}>
              {(info) => (
                <div class="flex items-center justify-between gap-2 rounded-[8px] border border-line bg-hover-paper px-3 py-2">
                  <span class="font-mono text-[16px] font-semibold tracking-wider text-title select-all">
                    {formatPairCode(info().code)}
                  </span>
                  <Btn
                    iconName="copy"
                    label="复制"
                    size="sm"
                    variant="default"
                    onPress={() =>
                      void navigator.clipboard?.writeText(info().code).catch(() => undefined)
                    }
                  />
                </div>
              )}
            </Show>
          </div>
        </SettingCard>

        <SettingCard title={`已配对设备 ${devices().length}`}>
          <Show
            when={devices().length > 0}
            fallback={<EmptyNote label="暂无其他设备" class="py-4" />}
          >
            <For each={devices()}>
              {(dev, idx) => (
                <SettingRow
                  label={dev.label || dev.id}
                  meta={`${dev.id}  ${describeScopes(dev.scopes)}`}
                  divider={idx() > 0}
                >
                  <Btn
                    label="吊销"
                    size="sm"
                    variant="ghost"
                    disabled={busy() || dev.id === currentDevice()?.id}
                    onPress={() => void handleRevoke(dev.id)}
                  />
                </SettingRow>
              )}
            </For>
          </Show>
        </SettingCard>
      </Show>
    </div>
  )
}

// ── 5. AppearanceSettingsSection ─────────────────────────────────────────────

export { AppearanceSettingsSection } from './AppearanceSection.tsx'
