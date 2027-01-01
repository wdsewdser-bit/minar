import { bi } from './i18n.ts'
/**
 * Unified mature Chinese product terminology glossary for Minar NSH UI.
 *
 * Pure TypeScript (zero NSH runtime imports) so Node tests, headless suites,
 * and TSX components share the exact same idiomatic copy with zero English
 * leakage or literal translationese.
 */

import type {
  ClaudeChannel,
  ContextUsage,
  FeaturePreset,
  PictureStyle,
  ThinkingLevel,
  Tier,
  UltraRole,
} from '../protocol/types.ts'

// ── Core Navigation & Dialog Copy ────────────────────────────────────────────

export const COPY = {
  newChat: bi('New chat', '新建对话'),
  backToChat: bi('Back to the conversation', '返回对话'),
  settings: bi('Settings', '设置'),
  globalSearch: bi('Global search', '全局搜索'),
  renameChat: bi('Rename chat', '重命名对话'),
  deleteChat: bi('Delete chat', '删除对话'),
  branchChat: bi('Create branch', '创建分支'),
  sessionInstructions: bi('Session instructions', '会话指令'),
  approvalQueue: bi('Pending approvals', '待确认请求'),
  usageDetails: bi('Usage details', '用量明细'),
  commandPalette: bi('Command palette', '命令面板'),
  revertChanges: bi('Revert changes', '回滚变更'),
  previewRevert: bi('Preview revert', '预览回滚'),
  checkpoint: bi('Checkpoint', '检查点'),
  archive: bi('Archived', '已归档'),
  filterAndGroup: bi('Filter and group', '筛选与分组'),
  inspector: bi('Inspector', '检查器'),
} as const

// ── Permission Actions & Policies (replaces English fallback leaks) ──────────

export function permissionActionLabelZh(action: string): string {
  const normalized = action.trim()
  if (!normalized) return bi('Operation needs approval', '需要确认操作')
  if (normalized === 'bash' || normalized === 'shell' || normalized === 'run_command') {
    return bi('Run command', '执行命令')
  }
  if (normalized === 'write' || normalized === 'write_file') return bi('Write file', '写入文件')
  if (normalized === 'edit' || normalized === 'patch' || normalized === 'change_file') {
    return bi('Change a file', '修改文件')
  }
  if (normalized === 'read' || normalized === 'read_file') return bi('Read a file', '读取文件')
  if (normalized === 'browser' || normalized === 'use_browser')
    return bi('Use built-in browser', '使用内置浏览器')
  if (normalized === 'run_code' || normalized === 'code') return bi('Execute code', '执行代码')
  if (normalized === 'subagent' || normalized === 'spawn_subagent')
    return bi('Start a subagent', '派发子代理')
  if (normalized.startsWith('mcp:')) {
    return bi(`Call MCP tool: ${normalized.slice(4)}`, `调用 MCP 工具：${normalized.slice(4)}`)
  }
  if (normalized.startsWith('mcp__')) {
    return bi(
      `Call MCP tool: ${normalized.slice(5).replace(/__/g, ' / ')}`,
      `调用 MCP 工具：${normalized.slice(5).replace(/__/g, ' / ')}`,
    )
  }
  return bi(`Approve operation: ${normalized}`, `确认操作：${normalized}`)
}

export const PERMISSION_POLICY_LABELS: Readonly<Record<string, string>> = {
  default: bi('Ask every time', '每次询问'),
  auto_edits: bi('Allow edits', '允许编辑'),
  auto_approve: bi('Allow everything', '全部允许'),
}

export function permissionPolicyLabelZh(policyId: string | undefined): string {
  const key = policyId ?? 'default'
  return PERMISSION_POLICY_LABELS[key] ?? bi('Ask every time', '每次询问')
}

// ── Composer Delivery & Actions ──────────────────────────────────────────────

export const DELIVERY_OPTIONS = [
  {
    id: 'queue' as const,
    name: bi('Queue', '队列'),
    accessibilityLabel: bi('Queue message', '队列发送'),
  },
  {
    id: 'steer' as const,
    name: bi('Steer', '插话'),
    accessibilityLabel: bi('Steer immediately', '立即插话'),
  },
] as const

// ── Thinking / Reasoning Effort (100% unified across popover, statusline & settings) ─

export const THINKING_LABELS_SHORT: Readonly<Record<ThinkingLevel, string>> = {
  off: 'Off',
  low: 'Low',
  medium: 'Medium',
  high: 'High',
  xhigh: 'Xhigh',
  max: 'Max',
  persistent: 'Persistent',
}

export const THINKING_LABELS_FULL: Readonly<Record<ThinkingLevel, string>> = {
  off: 'Off',
  low: 'Low',
  medium: 'Medium',
  high: 'High',
  xhigh: 'Xhigh',
  max: 'Max',
  persistent: 'Persistent',
}

export function thinkingLabelShortZh(level: string | null | undefined): string {
  if (!level) return 'Medium'
  return (THINKING_LABELS_SHORT as Record<string, string>)[level] ?? level
}

export function thinkingLabelFullZh(level: string | null | undefined): string {
  if (!level) return ''
  return (THINKING_LABELS_FULL as Record<string, string>)[level] ?? level
}

// ── Model Tiers & Ultra Roles ────────────────────────────────────────────────

export const TIER_SHORT_LABELS: Readonly<Record<Tier, string>> = {
  low: bi('Low', '轻量'),
  med: bi('Standard', '标准'),
  high: bi('High', '主力'),
  xhigh: bi('Flagship', '旗舰'),
}

export const TIER_FULL_LABELS: Readonly<Record<Tier, string>> = {
  low: bi('Low', '轻量 (Low)'),
  med: bi('Medium', '标准 (Med)'),
  high: bi('High', '主力 (High)'),
  xhigh: bi('Extra high', '旗舰 (XHigh)'),
}

export const ULTRA_ROLE_LABELS: ReadonlyArray<readonly [UltraRole, string]> = [
  ['main', bi('Main conversation', '主对话')],
  ['lead', bi('Coordinator', '协调代理')],
  ['one_shot', bi('One-shot subagent', '单次子代理')],
  ['resident', bi('Resident subagent', '常驻子代理')],
  ['review', bi('Reviewer', '审查代理')],
]

// ── Telemetry & Context Microcopy Glossary (single source of truth across HUD, HoverCard & Inspector) ─

export const TELEMETRY_COPY = {
  contextTitle: bi('Context capacity', '上下文容量'),
  contextUsed: bi('Current usage', '当前占用'),
  contextSource: bi('Measurement basis', '统计口径'),
  handoffSoftRemind: bi('Rollover reminder', '换窗提醒'),
  handoffAutoRollover: bi('Automatic rollover', '自动换窗'),
  cacheTitle: bi('Prompt cache', '提示词缓存'),
  cacheShortPrefix: bi('Cache', '缓存'),
  cacheHitRate: bi('Cache hit rate', '缓存命中率'),
  cacheRemainingTtl: bi('Remaining lifetime', '剩余有效期'),
  cacheWarm: bi('Cache ready', '缓存就绪'),
  cacheActive: bi('Cache keepalive', '缓存保活'),
  cacheExpired: bi('Cache expired', '缓存已过期'),
  cacheExpiredShort: bi('Cache expired', '缓存过期'),
  cacheNone: bi('No cache', '暂无缓存'),
  tokensTitle: bi('Session token totals', '会话 Token 统计'),
  turnUsageTitle: bi('Current turn usage', '本轮用量'),
  inputTokens: bi('Input tokens', '输入 Token'),
  outputTokens: bi('Output tokens', '输出 Token'),
  cacheReadTokens: bi('Cache read tokens', '缓存读取'),
  cacheWriteTokens: bi('Cache write tokens', '缓存写入'),
  quotaFiveHour: bi('5-hour quota', '5 小时额度'),
  quotaWeekly: bi('Weekly limit', '每周额度'),
  quotaResetIn: bi('Time until reset', '重置倒计时'),
  clickForContext: bi('Click to open context details', '点击打开上下文详情'),
  clickForReceipt: bi('Click to view run receipt', '点击查看执行回执'),
} as const

export function contextSourceLabelZh(source: ContextUsage['source'] | undefined): string {
  if (source === 'reported_canonical') return bi('API reported', '接口实测')
  if (source === 'local_estimated') return bi('Locally estimated', '本地估算')
  return bi('No data yet', '暂无数据')
}

// ── Inspector 6 Views ────────────────────────────────────────────────────────

export const INSPECTOR_VIEW_LABELS = {
  diff: bi('Changes', '变更'),
  context: bi('Context', '上下文'),
  jobs: bi('Background job', '后台任务'),
  agents: bi('Subagents', '子代理'),
  ledger: bi('Ledger', '工作备忘'),
  auto: bi('Scheduled tasks', '定时任务'),
} as const

export const DIFF_LAYOUT_LABELS = [
  { id: 'unified' as const, name: bi('Unified', '统一') },
  { id: 'split' as const, name: bi('Side by side', '并排') },
] as const

// ── Settings Sections, Presets & Upstream PR #252 Picture Styles ─────────────

export const SETTINGS_SECTION_TITLES = {
  features: bi('Presets', '运行预设'),
  tiers: bi('Models and tiers', '模型与档位'),
  providers: bi('Model providers', '模型服务商'),
  devices: bi('Devices', '设备管理'),
  appearance: bi('Appearance and general', '外观与通用'),
  advanced: bi('Context and features', '上下文与能力'),
  decision: bi('Automation and quotas', '自动化与额度'),
  mcp: bi('MCP servers', 'MCP 服务'),
} as const

export const PRESET_DEFINITIONS: readonly {
  readonly id: FeaturePreset
  readonly name: string
  readonly tags: readonly string[]
}[] = [
  {
    id: 'ultra_saver',
    name: bi('Maximum savings', '极致节省'),
    tags: [
      bi('Compact dual-tool surface', '精简双工具'),
      bi('Automatic handoff', '自动交接'),
      bi('Output compression', '输出压缩'),
    ],
  },
  {
    id: 'balanced',
    name: bi('Balanced', '均衡模式'),
    tags: [
      bi('Separate tools', '独立工具集'),
      bi('Automatic handoff', '自动交接'),
      bi('Syntax check', '语法预检'),
    ],
  },
  {
    id: 'vanilla_classic',
    name: bi('Native classic', '原生经典'),
    tags: [
      bi('Separate tools', '独立工具集'),
      bi('Full history', '完整历史'),
      bi('No intervention', '零干预'),
    ],
  },
]

export const CLAUDE_CHANNELS: readonly { readonly id: ClaudeChannel; readonly name: string }[] = [
  { id: 'sdk', name: 'SDK' },
  { id: 'sdk_harness', name: bi('SDK custom identifier', 'SDK 自定义标识') },
  { id: 'interactive_cli', name: bi('Interactive CLI', '交互式 CLI') },
]

export type PictureStyleSelection = '' | PictureStyle

export const PICTURE_STYLE_OPTIONS: readonly {
  readonly value: PictureStyleSelection
  readonly label: string
  readonly meta?: string
}[] = [
  { value: '', label: bi('Auto', '自动') },
  { value: 'roomy', label: bi('Roomy', '宽松 (Roomy)') },
  { value: 'standard', label: bi('Standard', '标准 (Standard)') },
  { value: 'proportional', label: bi('Proportional', '比例字体 (Proportional)'), meta: '-7%' },
  { value: 'ditto', label: bi('Ditto', '省略重复前缀 (Ditto)'), meta: '-11%' },
  { value: 'condensed', label: bi('Condensed', '紧凑字体 (Condensed)'), meta: '-24%' },
  { value: 'compact', label: bi('Compact', '极限压缩 (Compact)'), meta: '-8%' },
]
