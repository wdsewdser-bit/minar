import type { MinarController } from '../../kernel/store.ts'
import { errorText } from '../../protocol/lib/errors.ts'
import type {
  ClaudeChannel,
  FeaturePreset,
  ThinkingLevel,
  Tier,
  UltraRole,
} from '../../protocol/types.ts'
import {
  CLAUDE_CHANNELS,
  PRESET_DEFINITIONS,
  SETTINGS_SECTION_TITLES,
  THINKING_LABELS_FULL,
  TIER_FULL_LABELS,
  ULTRA_ROLE_LABELS,
} from '../../theme/copy.ts'
import { bi } from '../../theme/i18n.ts'
import type { IconName } from '../Icon.tsx'

export type SettingsSection =
  'features' | 'tiers' | 'providers' | 'devices' | 'appearance' | 'advanced' | 'decision' | 'mcp'

export interface SettingsSectionMeta {
  readonly id: SettingsSection
  readonly title: string
  readonly icon: IconName
  readonly advanced?: boolean
  readonly keywords: string
}

export const SETTINGS_SECTIONS: readonly SettingsSectionMeta[] = [
  {
    id: 'features',
    title: SETTINGS_SECTION_TITLES.features,
    icon: 'sliders',
    keywords:
      'preset ultra_saver balanced vanilla_classic 预设 运行预设 极致节省 均衡 经典 服务器 磁盘',
  },
  {
    id: 'tiers',
    title: SETTINGS_SECTION_TITLES.tiers,
    icon: 'cpu',
    keywords:
      'model pool tier low med high xhigh ultra role thinking 模型 档位 可用模型 轻量 标准 主力 旗舰',
  },
  {
    id: 'providers',
    title: SETTINGS_SECTION_TITLES.providers,
    icon: 'server',
    keywords:
      'provider api key base_url claude channel sdk chatgpt agy account 服务商 供应商 账号 通道',
  },
  {
    id: 'devices',
    title: SETTINGS_SECTION_TITLES.devices,
    icon: 'phone',
    keywords: 'device pair code revoke logout scope 设备 配对 配对码 吊销 退出登录',
  },
  {
    id: 'appearance',
    title: SETTINGS_SECTION_TITLES.appearance,
    icon: 'sun',
    keywords:
      'appearance language locale palette theme custom color wallpaper background image scrim blur statusline mode dark light system claude chatgpt prose font serif sans 外观 语言 中文 英文 配色 主题 自定义 背景 图片 壁纸 遮罩 模糊 状态栏 字体',
  },
  {
    id: 'advanced',
    title: SETTINGS_SECTION_TITLES.advanced,
    icon: 'gear',
    advanced: true,
    keywords:
      'context window max output handoff image ttl cache keepalive text_pictures condensed 上下文 能力 缓存 文本转图',
  },
  {
    id: 'decision',
    title: SETTINGS_SECTION_TITLES.decision,
    icon: 'clock',
    advanced: true,
    keywords:
      'quota automation credits decision auto tier early stop prefetch 定时任务 额度 自动档位 决策',
  },
  {
    id: 'mcp',
    title: SETTINGS_SECTION_TITLES.mcp,
    icon: 'plug',
    advanced: true,
    keywords: 'mcp server stdio tools reconnect 服务 服务器 工具 重连',
  },
]

export const BASIC_SECTIONS: readonly SettingsSectionMeta[] = SETTINGS_SECTIONS.filter(
  (item) => !item.advanced,
)

export const ADVANCED_SECTIONS: readonly SettingsSectionMeta[] = SETTINGS_SECTIONS.filter((item) =>
  Boolean(item.advanced),
)

export function getSectionMeta(id: SettingsSection): SettingsSectionMeta {
  return SETTINGS_SECTIONS.find((item) => item.id === id) ?? SETTINGS_SECTIONS[0]
}

export interface SettingsSearchHit {
  readonly id: string
  readonly section: SettingsSection
  readonly label: string
  readonly sectionTitle: string
}

const SEARCH_ENTRIES: readonly {
  readonly id: string
  readonly section: SettingsSection
  readonly label: string
  readonly keywords: string
}[] = [
  {
    id: 'preset-mode',
    section: 'features',
    label: bi('Presets', '运行预设'),
    keywords: 'preset ultra_saver balanced vanilla_classic 极致节省 均衡 经典',
  },
  {
    id: 'server-health',
    section: 'features',
    label: bi('Server and disk', '服务器与磁盘'),
    keywords: 'disk sqlite wal hot deploy health 磁盘 数据库 热更新',
  },
  {
    id: 'four-tiers',
    section: 'tiers',
    label: bi('Four model tiers', '四档位模型'),
    keywords: 'low med high xhigh tier thinking effort 轻量 标准 主力 旗舰',
  },
  {
    id: 'ultra-roles',
    section: 'tiers',
    label: bi('Ultra roles and their default tiers', 'Ultra 角色默认档位'),
    keywords: 'ultra main lead one_shot resident review 角色 默认档位',
  },
  {
    id: 'model-pool',
    section: 'tiers',
    label: bi('Available models', '可用模型'),
    keywords: 'model pool enable disable vision context 可用模型 模型池',
  },
  {
    id: 'provider-list',
    section: 'providers',
    label: bi('Model providers', '模型服务商'),
    keywords: 'provider api key base_url openai anthropic deepseek 服务商',
  },
  {
    id: 'claude-channel',
    section: 'providers',
    label: bi('Claude channel', 'Claude 通道'),
    keywords: 'claude sdk sdk_harness interactive_cli 通道',
  },
  {
    id: 'device-pair',
    section: 'devices',
    label: bi('Device pairing code', '设备配对码'),
    keywords: 'pair code qr copy 配对码',
  },
  {
    id: 'device-list',
    section: 'devices',
    label: bi('Paired devices', '已配对设备'),
    keywords: 'paired devices revoke 设备 吊销',
  },
  {
    id: 'language',
    section: 'appearance',
    label: bi('Language', '语言'),
    keywords: 'language locale english chinese 语言 中文 英文',
  },
  {
    id: 'theme-palette',
    section: 'appearance',
    label: bi('Visual style and appearance mode', '视觉风格与外观模式'),
    keywords: 'palette claude chatgpt dark light system 配色 主题',
  },
  {
    id: 'prose-font',
    section: 'appearance',
    label: bi('Prose typography', '正文排版'),
    keywords: 'prose font serif sans 正文 排版 衬线 无衬线',
  },
  {
    id: 'custom-theme',
    section: 'appearance',
    label: bi('Custom theme colors', '自定义主题色调'),
    keywords:
      'custom theme color hex palette paper frame accent ink 自定义 主题 配色 色调 对比度 导入 导出',
  },
  {
    id: 'wallpaper-bg',
    section: 'appearance',
    label: bi('Wallpaper and readability', '背景图片与可读性'),
    keywords:
      'wallpaper background image photo blur scrim opacity position crop focus 背景 图片 壁纸 遮罩 模糊 侧边栏 位置 取景 焦点 裁剪',
  },
  {
    id: 'statusline-toggle',
    section: 'appearance',
    label: bi('Statusline visibility and density', '状态栏显示与密度'),
    keywords: 'statusline hud hide show toggle compact full 状态栏 隐藏 关闭 显示 密度 精简 完整',
  },
  {
    id: 'context-limits',
    section: 'advanced',
    label: bi('Context and output limits', '上下文与输出上限'),
    keywords: 'context window max output handoff 上下文 输出 交接',
  },
  {
    id: 'feature-flags',
    section: 'advanced',
    label: bi('Core feature switches', '核心能力开关'),
    keywords: 'skeletal handoff rewind squash browser web search subagents 开关',
  },
  {
    id: 'picture-styles',
    section: 'advanced',
    label: bi('Text-to-image styles', '文本转图样式'),
    keywords: 'text_pictures condensed roomy standard proportional ditto compact 文本转图',
  },
  {
    id: 'cache-keepalive',
    section: 'advanced',
    label: bi('Prompt cache keepalive', '提示词缓存保活'),
    keywords: 'cache keepalive ttl interval 缓存 保活',
  },
  {
    id: 'quota-auto',
    section: 'decision',
    label: bi('Quota auto-wrap-up', '额度自动收尾'),
    keywords: 'quota threshold credits fallback 额度 自动收尾',
  },
  {
    id: 'decision-auto',
    section: 'decision',
    label: bi('Automatic tier and continuation', '自动档位与续跑决策'),
    keywords: 'auto tier mode effort early stop prefetch 自动档位 决策',
  },
  {
    id: 'mcp-servers',
    section: 'mcp',
    label: bi('MCP servers and reconnect', 'MCP 服务与重连'),
    keywords: 'mcp server stdio tools reconnect 服务 重连',
  },
]

export function searchSettings(query: string): readonly SettingsSearchHit[] {
  const q = query.trim().toLowerCase()
  if (!q) return []
  const hits: SettingsSearchHit[] = []
  const seen = new Set<string>()

  for (const sec of SETTINGS_SECTIONS) {
    if (`${sec.title} ${sec.id} ${sec.keywords}`.toLowerCase().includes(q)) {
      const id = `sec-${sec.id}`
      seen.add(id)
      hits.push({
        id,
        section: sec.id,
        label: sec.title,
        sectionTitle: sec.advanced ? bi('Advanced', '高级') : bi('Basic', '基础'),
      })
    }
  }
  for (const entry of SEARCH_ENTRIES) {
    if (`${entry.label} ${entry.keywords}`.toLowerCase().includes(q) && !seen.has(entry.id)) {
      seen.add(entry.id)
      hits.push({
        id: entry.id,
        section: entry.section,
        label: entry.label,
        sectionTitle: getSectionMeta(entry.section).title,
      })
    }
    if (hits.length >= 10) break
  }
  return hits.slice(0, 10)
}

export interface SettingsSectionProps {
  readonly controller: MinarController
}

export const TIER_ORDER: readonly Tier[] = ['low', 'med', 'high', 'xhigh']
export const TIER_LABELS: Readonly<Record<Tier, string>> = TIER_FULL_LABELS
export const ALL_THINKING_LEVELS: readonly ThinkingLevel[] = [
  'off',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
  'persistent',
]
export const THINKING_LABELS: Readonly<Record<ThinkingLevel, string>> = THINKING_LABELS_FULL
export const ULTRA_ROLES: ReadonlyArray<readonly [UltraRole, string]> = ULTRA_ROLE_LABELS
export const CLAUDE_CHANNEL_OPTIONS: readonly {
  readonly id: ClaudeChannel
  readonly name: string
}[] = CLAUDE_CHANNELS
export const PRESET_ITEMS: readonly {
  readonly id: FeaturePreset
  readonly name: string
  readonly tags: readonly string[]
}[] = PRESET_DEFINITIONS

export const PROVIDER_KIND_OPTIONS = [
  { value: 'chat_completions', label: 'OpenAI Chat' },
  { value: 'responses', label: 'OpenAI Responses' },
  { value: 'deepseek', label: 'DeepSeek' },
  { value: 'anthropic', label: 'Anthropic' },
] as const

export function errorMessage(err: unknown): string {
  return errorText(err)
}

export function formatBytes(bytes: number | null | undefined): string {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes < 0) return '—'
  if (bytes >= 1024 ** 4) return `${(bytes / 1024 ** 4).toFixed(1)} TB`
  if (bytes >= 1024 ** 3)
    return `${(bytes / 1024 ** 3).toFixed(bytes >= 10 * 1024 ** 3 ? 1 : 2)} GB`
  if (bytes >= 1024 ** 2)
    return `${(bytes / 1024 ** 2).toFixed(bytes >= 100 * 1024 ** 2 ? 0 : 1)} MB`
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`
  return `${Math.round(bytes)} B`
}

export function formatTokenInput(n: number | null | undefined): string {
  if (n === null || n === undefined) return ''
  return n >= 1000 && n % 1000 === 0 ? `${n / 1000}k` : String(n)
}

export function parseTokenInput(
  raw: string,
  min: number,
  max: number,
):
  | { readonly ok: true; readonly value: number | null }
  | { readonly ok: false; readonly error: string } {
  const text = raw.trim()
  if (!text) return { ok: true, value: null }
  const match = /^([0-9]+(?:\.[0-9]+)?)\s*(k)?$/i.exec(text)
  if (!match)
    return {
      ok: false,
      error: bi(
        'Enter an integer or use a k suffix (e.g. 256k)',
        '请输入整数或带 k 后缀（如 256k）',
      ),
    }
  const value = Number(match[1]) * (match[2] ? 1000 : 1)
  if (!Number.isInteger(value))
    return { ok: false, error: bi('Token count must be an integer', 'Token 数量必须为整数') }
  if (value < min || value > max)
    return {
      ok: false,
      error: bi(`Value must be between ${min} and ${max}`, `范围须在 ${min} 至 ${max} 之间`),
    }
  return { ok: true, value }
}

export function formatPairCode(code: string): string {
  const cleaned = code.replace(/[-\s]/g, '').toUpperCase()
  return cleaned.length === 8 ? `${cleaned.slice(0, 4)}-${cleaned.slice(4)}` : code
}

const SCOPE_LABELS: Readonly<Record<string, string>> = {
  read: bi('Read', '读取'),
  send: bi('Send', '发送'),
  approve: bi('Approve', '审批'),
  manage: bi('Manage', '管理'),
  exec: bi('Execute', '执行'),
}

export function describeScopes(scopes: readonly string[]): string {
  return scopes.length === 0 ? '—' : scopes.map((s) => SCOPE_LABELS[s] ?? s).join('、')
}

export function parseMcpArgsInput(
  raw: string,
):
  | { readonly ok: true; readonly value: string[] }
  | { readonly ok: false; readonly error: string } {
  const trimmed = raw.trim()
  if (!trimmed) return { ok: true, value: [] }
  if (trimmed.startsWith('[')) {
    try {
      const parsed: unknown = JSON.parse(trimmed)
      if (!Array.isArray(parsed) || !parsed.every((item) => typeof item === 'string')) {
        return {
          ok: false,
          error: bi('Arguments JSON must be an array of strings', '参数 JSON 须为字符串数组'),
        }
      }
      return { ok: true, value: parsed }
    } catch {
      return { ok: false, error: bi('Invalid arguments JSON', '参数 JSON 格式错误') }
    }
  }
  return { ok: true, value: trimmed.split(/\s+/).filter((token) => token.length > 0) }
}
