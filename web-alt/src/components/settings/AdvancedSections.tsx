import { createEffect, createSignal, For, type JSX, Show } from 'solid-js'
import type {
  CacheKeepaliveConfig,
  DecisionSettings,
  McpConfig,
  McpStateResponse,
} from '../../kernel/store.ts'
import type { HarnessFeatures, PictureStyle, QuotaAutomationConfig } from '../../protocol/types.ts'
import { PICTURE_STYLE_OPTIONS, type PictureStyleSelection } from '../../theme/copy.ts'
import {
  Badge,
  Btn,
  CompactSelect,
  EmptyNote,
  ErrorAlert,
  SegmentedControl,
  SettingCard,
  SettingRow,
  ToggleSwitch,
} from '../Primitives.tsx'
import {
  errorMessage,
  formatTokenInput,
  parseMcpArgsInput,
  parseTokenInput,
  type SettingsSectionProps,
} from './types.ts'

// ── 6. FeaturesAdvancedSection ───────────────────────────────────────────────

type BoolFeatureKey = {
  [K in keyof HarnessFeatures]: HarnessFeatures[K] extends boolean ? K : never
}[keyof HarnessFeatures]

const FEATURE_TOGGLES: readonly {
  readonly key: BoolFeatureKey
  readonly label: string
  readonly meta: string
}[] = [
  {
    key: 'enable_skeletal_handoff',
    label: '摘要交接',
    meta: '上下文接近上限时自动精炼交接至新窗口',
  },
  { key: 'enable_bash_compress', label: '压缩命令输出', meta: '自动裁剪冗长终端输出节省上下文' },
  {
    key: 'text_pictures',
    label: '长文本转图片',
    meta: '按模型计费策略将长工具结果转为图片以省 Token',
  },
  { key: 'program_pictures', label: '代码/日志转图', meta: '将程序输出与代码片段渲染为高可读图片' },
  {
    key: 'handoff_pictures',
    label: '压缩上下文交接包',
    meta: '下一窗口将可恢复的历史任务详情转图片；当前任务与精确锚点保留文本',
  },
  { key: 'enable_subagents', label: '启用子代理', meta: '允许主代理派发只读或并行子代理' },
  { key: 'enable_turn_quota', label: '回合额度提示', meta: '在对话底部展示本轮配额消耗' },
]

export function FeaturesAdvancedSection(props: SettingsSectionProps): JSX.Element {
  const [ctxDraft, setCtxDraft] = createSignal(
    formatTokenInput(props.controller.globalContextWindow()),
  )
  const [outDraft, setOutDraft] = createSignal(
    formatTokenInput(props.controller.globalMaxOutputTokens()),
  )
  const [keepalive, setKeepalive] = createSignal<CacheKeepaliveConfig | null>(null)
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)

  const features = () => props.controller.store.features()

  createEffect(() => {
    setCtxDraft(formatTokenInput(props.controller.globalContextWindow()))
    setOutDraft(formatTokenInput(props.controller.globalMaxOutputTokens()))
  })

  createEffect(() => {
    if (props.controller.store.connection().status !== 'connected') return
    void props.controller
      .loadCacheKeepalive()
      .then(setKeepalive)
      .catch(() => undefined)
  })

  const patchFeature = async (patch: Partial<HarnessFeatures>): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      await props.controller.saveFeatures({ scope: 'machine', patch })
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const saveLimits = async (): Promise<void> => {
    const parsedCtx = parseTokenInput(ctxDraft(), 8_000, 2_000_000)
    if (!parsedCtx.ok) {
      setError(parsedCtx.error)
      return
    }
    const parsedOut = parseTokenInput(outDraft(), 512, 200_000)
    if (!parsedOut.ok) {
      setError(parsedOut.error)
      return
    }
    setBusy(true)
    setError(null)
    try {
      await props.controller.saveFeatures({
        scope: 'machine',
        global_context_window: parsedCtx.value,
        default_max_output_tokens: parsedOut.value,
      })
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const defaultPictureStyle = (): PictureStyleSelection =>
    features().text_picture_styles?.default ?? ''

  const saveDefaultPictureStyle = async (val: PictureStyleSelection): Promise<void> => {
    const nextStyles: Record<string, PictureStyle> = { ...(features().text_picture_styles ?? {}) }
    if (!val) delete nextStyles.default
    else nextStyles.default = val
    await patchFeature({ text_picture_styles: nextStyles })
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <SettingCard title="上下文与输出上限">
        <SettingRow label="全局上下文窗口" meta="支持整数或 k 后缀（如 256k）">
          <input
            type="text"
            value={ctxDraft()}
            onInput={(e) => setCtxDraft(e.currentTarget.value)}
            class="h-8 w-[148px] shrink-0 rounded-[7px] border border-edge bg-raised px-2.5 text-right font-mono text-[12.5px] text-title shadow-control"
          />
        </SettingRow>
        <SettingRow label="默认最大输出 Token" divider>
          <input
            type="text"
            value={outDraft()}
            onInput={(e) => setOutDraft(e.currentTarget.value)}
            placeholder="自动"
            class="h-8 w-[148px] shrink-0 rounded-[7px] border border-edge bg-raised px-2.5 text-right font-mono text-[12.5px] text-title shadow-control"
          />
        </SettingRow>
        <div class="flex justify-end border-t border-line py-2.5">
          <Btn
            label={busy() ? '保存中…' : '保存上限'}
            size="sm"
            variant="solid"
            disabled={busy()}
            onPress={() => void saveLimits()}
          />
        </div>
      </SettingCard>

      <SettingCard title="核心能力开关">
        <For each={FEATURE_TOGGLES}>
          {(item, idx) => (
            <SettingRow label={item.label} meta={item.meta} divider={idx() > 0}>
              <ToggleSwitch
                checked={Boolean(features()[item.key])}
                disabled={busy()}
                accessibilityLabel={item.label}
                onChange={(next) => void patchFeature({ [item.key]: next })}
              />
            </SettingRow>
          )}
        </For>
        <Show when={features().text_pictures}>
          <SettingRow label="默认文本转图样式" meta="控制长文本渲染图片时的排版密度" divider>
            <CompactSelect
              options={PICTURE_STYLE_OPTIONS}
              value={defaultPictureStyle()}
              size="md"
              width="sm"
              minMenuWidth={180}
              disabled={busy()}
              onChange={(val) => void saveDefaultPictureStyle(val)}
            />
          </SettingRow>
        </Show>
      </SettingCard>

      <Show when={keepalive()}>
        {(ka) => (
          <SettingCard title="提示词缓存保活">
            <SettingRow label="启用空闲保活" meta="在 Prompt Cache 过期前低成本续热">
              <ToggleSwitch
                checked={ka().enabled}
                disabled={busy()}
                accessibilityLabel="启用空闲保活"
                onChange={async (next) => {
                  setBusy(true)
                  setError(null)
                  try {
                    const saved = await props.controller.saveCacheKeepalive({
                      ...ka(),
                      enabled: next,
                    })
                    setKeepalive(saved)
                  } catch (err) {
                    setError(errorMessage(err))
                  } finally {
                    setBusy(false)
                  }
                }}
              />
            </SettingRow>
          </SettingCard>
        )}
      </Show>
    </div>
  )
}

// ── 7. DecisionAutomationSection ─────────────────────────────────────────────

export function DecisionAutomationSection(props: SettingsSectionProps): JSX.Element {
  const [quotaAuto, setQuotaAuto] = createSignal<QuotaAutomationConfig | null>(null)
  const [decision, setDecision] = createSignal<DecisionSettings | null>(
    props.controller.decisionSettings(),
  )
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)

  createEffect(() => {
    if (props.controller.store.connection().status !== 'connected') return
    void props.controller
      .loadQuotaAutomation()
      .then(setQuotaAuto)
      .catch(() => undefined)
    void props.controller
      .loadDecision()
      .then(setDecision)
      .catch(() => undefined)
  })

  const updateQuota = async (patch: Partial<QuotaAutomationConfig>): Promise<void> => {
    const cur = quotaAuto()
    if (!cur) return
    setBusy(true)
    setError(null)
    try {
      setQuotaAuto(await props.controller.saveQuotaAutomation({ ...cur, ...patch }))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const updateDecision = async (patch: Partial<DecisionSettings>): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      setDecision(await props.controller.saveDecision(patch))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error()} />

      <Show when={quotaAuto()}>
        {(qa) => (
          <SettingCard title="额度自动收尾">
            <SettingRow label="启用额度保护" meta="接近订阅额度阈值时自动收尾，防止中途硬停">
              <ToggleSwitch
                checked={qa().enabled}
                disabled={busy()}
                accessibilityLabel="启用额度保护"
                onChange={(next) => void updateQuota({ enabled: next })}
              />
            </SettingRow>
            <SettingRow label="积分兜底" meta="主额度耗尽后回退至按量积分" divider>
              <ToggleSwitch
                checked={qa().credits_fallback}
                disabled={busy()}
                accessibilityLabel="积分兜底"
                onChange={(next) => void updateQuota({ credits_fallback: next })}
              />
            </SettingRow>
          </SettingCard>
        )}
      </Show>

      <Show when={decision()}>
        {(dec) => (
          <SettingCard title="自动档位与续跑决策">
            <SettingRow label="自动档位 / 推理深度" meta="按任务复杂度动态调整模型或思考深度">
              <ToggleSwitch
                checked={Boolean(dec().auto_tier)}
                disabled={busy()}
                accessibilityLabel="自动档位"
                onChange={(next) => void updateDecision({ auto_tier: next })}
              />
            </SettingRow>
            <SettingRow label="自动调度维度" divider>
              <SegmentedControl
                options={[
                  { id: 'tier', name: '按档位' },
                  { id: 'effort', name: '按推理深度' },
                ]}
                value={dec().auto_tier_mode ?? 'tier'}
                size="md"
                width="sm"
                onChange={(next) => void updateDecision({ auto_tier_mode: next })}
              />
            </SettingRow>
            <SettingRow label="智能预取上下文" divider>
              <ToggleSwitch
                checked={Boolean(dec().prefetch_next)}
                disabled={busy()}
                accessibilityLabel="智能预取"
                onChange={(next) => void updateDecision({ prefetch_next: next })}
              />
            </SettingRow>
            <SettingRow label="早停检测" divider>
              <ToggleSwitch
                checked={Boolean(dec().early_stop)}
                disabled={busy()}
                accessibilityLabel="早停检测"
                onChange={(next) => void updateDecision({ early_stop: next })}
              />
            </SettingRow>
          </SettingCard>
        )}
      </Show>
    </div>
  )
}

// ── 8. McpSettingsSection ────────────────────────────────────────────────────

export function McpSettingsSection(props: SettingsSectionProps): JSX.Element {
  const [mcpState, setMcpState] = createSignal<McpStateResponse | null>(null)
  const [addOpen, setAddOpen] = createSignal(false)
  const [nameDraft, setNameDraft] = createSignal('')
  const [cmdDraft, setCmdDraft] = createSignal('')
  const [argsDraft, setArgsDraft] = createSignal('')
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)

  const load = async (): Promise<void> => {
    if (props.controller.store.connection().status !== 'connected') return
    try {
      setMcpState(await props.controller.loadMcp())
    } catch (err) {
      setError(errorMessage(err))
    }
  }

  createEffect(() => {
    if (props.controller.store.connection().status === 'connected') void load()
  })

  const serverEntries = () => Object.entries(mcpState()?.config.servers ?? {})

  const handleAddServer = async (): Promise<void> => {
    const name = nameDraft().trim()
    const command = cmdDraft().trim()
    if (!name || !command) {
      setError('请输入服务名称与启动命令')
      return
    }
    const parsedArgs = parseMcpArgsInput(argsDraft())
    if (!parsedArgs.ok) {
      setError(parsedArgs.error)
      return
    }
    const nextConfig: McpConfig = {
      ...mcpState()?.config,
      servers: {
        ...(mcpState()?.config.servers ?? {}),
        [name]: {
          command,
          args: parsedArgs.value,
          enabled: true,
          env: {},
          timeout_secs: 60,
          allowed_tools: [],
          blocked_tools: [],
        },
      },
    }
    setBusy(true)
    setError(null)
    try {
      setMcpState(await props.controller.saveMcp(nextConfig))
      setNameDraft('')
      setCmdDraft('')
      setArgsDraft('')
      setAddOpen(false)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const setEagerTools = async (checked: boolean): Promise<void> => {
    const config = mcpState()?.config
    if (!config) return
    setBusy(true)
    setError(null)
    try {
      setMcpState(await props.controller.saveMcp({ ...config, eager_tool_definitions: checked }))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const handleReconnect = async (server?: string): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      setMcpState(await props.controller.reconnectMcp(server))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div class="flex flex-col gap-5">
      <ErrorAlert message={error() ?? mcpState()?.config_error} />

      <SettingCard
        title={`MCP 服务 ${serverEntries().length}`}
        headerRight={
          <div class="flex items-center gap-1">
            <Btn
              iconName="refresh"
              label="全部重连"
              size="sm"
              variant="ghost"
              disabled={busy()}
              onPress={() => void handleReconnect()}
            />
            <Btn
              iconName="plus"
              label={addOpen() ? '收起' : '添加服务'}
              size="sm"
              variant="ghost"
              onPress={() => setAddOpen((v) => !v)}
            />
          </div>
        }
      >
        <SettingRow label="始终加载 MCP 工具定义" meta="默认按需发现；开启后恢复完整加载">
          <ToggleSwitch
            checked={mcpState()?.config.eager_tool_definitions === true}
            onChange={(checked) => void setEagerTools(checked)}
            disabled={busy() || !mcpState() || !props.controller.canManage()}
            accessibilityLabel="始终加载 MCP 工具定义"
          />
        </SettingRow>
        <Show when={addOpen()}>
          <div class="flex flex-col gap-2 border-b border-line py-3">
            <input
              type="text"
              value={nameDraft()}
              onInput={(e) => setNameDraft(e.currentTarget.value)}
              placeholder="服务名称（如 filesystem）"
              class="h-8 rounded-[7px] border border-edge bg-raised px-2.5 text-[12px] text-title"
            />
            <input
              type="text"
              value={cmdDraft()}
              onInput={(e) => setCmdDraft(e.currentTarget.value)}
              placeholder="启动命令（如 npx / uvx）"
              class="h-8 rounded-[7px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title"
            />
            <input
              type="text"
              value={argsDraft()}
              onInput={(e) => setArgsDraft(e.currentTarget.value)}
              placeholder="参数（空格分隔或 JSON 数组）"
              class="h-8 rounded-[7px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title"
            />
            <div class="flex justify-end gap-1.5">
              <Btn label="取消" size="sm" variant="ghost" onPress={() => setAddOpen(false)} />
              <Btn
                label="保存"
                size="sm"
                variant="solid"
                disabled={busy()}
                onPress={() => void handleAddServer()}
              />
            </div>
          </div>
        </Show>

        <Show
          when={serverEntries().length > 0}
          fallback={<EmptyNote label="暂无 MCP 服务" class="py-4" />}
        >
          <For each={serverEntries()}>
            {([name, cfg], idx) => (
              <SettingRow
                label={name}
                meta={`${cfg.command} ${(cfg.args ?? []).join(' ')}`.trim()}
                divider={idx() > 0}
              >
                <Badge
                  label={cfg.enabled === false ? '已停用' : '已启用'}
                  tone={cfg.enabled === false ? 'neutral' : 'ok'}
                />
                <Btn
                  label="重连"
                  size="sm"
                  variant="ghost"
                  disabled={busy()}
                  onPress={() => void handleReconnect(name)}
                />
              </SettingRow>
            )}
          </For>
        </Show>
      </SettingCard>
    </div>
  )
}
