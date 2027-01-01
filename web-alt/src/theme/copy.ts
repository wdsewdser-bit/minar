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
  newChat: '新建对话',
  backToChat: '返回对话',
  settings: '设置',
  globalSearch: '全局搜索',
  renameChat: '重命名对话',
  deleteChat: '删除对话',
  branchChat: '创建分支',
  sessionInstructions: '会话指令',
  approvalQueue: '待确认请求',
  usageDetails: '用量明细',
  commandPalette: '命令面板',
  revertChanges: '回滚变更',
  previewRevert: '预览回滚',
  checkpoint: '检查点',
  archive: '已归档',
  filterAndGroup: '筛选与分组',
  inspector: '检查器',
} as const

// ── Permission Actions & Policies (replaces English fallback leaks) ──────────

export function permissionActionLabelZh(action: string): string {
  const normalized = action.trim()
  if (!normalized) return '需要确认操作'
  if (normalized === 'bash' || normalized === 'shell' || normalized === 'run_command') {
    return '执行命令'
  }
  if (normalized === 'write' || normalized === 'write_file') return '写入文件'
  if (normalized === 'edit' || normalized === 'patch' || normalized === 'change_file') {
    return '修改文件'
  }
  if (normalized === 'read' || normalized === 'read_file') return '读取文件'
  if (normalized === 'browser' || normalized === 'use_browser') return '使用内置浏览器'
  if (normalized === 'run_code' || normalized === 'code') return '执行代码'
  if (normalized === 'subagent' || normalized === 'spawn_subagent') return '派发子代理'
  if (normalized.startsWith('mcp:')) {
    return `调用 MCP 工具：${normalized.slice(4)}`
  }
  if (normalized.startsWith('mcp__')) {
    return `调用 MCP 工具：${normalized.slice(5).replace(/__/g, ' / ')}`
  }
  return `确认操作：${normalized}`
}

export const PERMISSION_POLICY_LABELS: Readonly<Record<string, string>> = {
  default: '每次询问',
  auto_edits: '允许编辑',
  auto_approve: '全部允许',
}

export function permissionPolicyLabelZh(policyId: string | undefined): string {
  const key = policyId ?? 'default'
  return PERMISSION_POLICY_LABELS[key] ?? '每次询问'
}

// ── Composer Delivery & Actions ──────────────────────────────────────────────

export const DELIVERY_OPTIONS = [
  { id: 'queue' as const, name: '队列', accessibilityLabel: '队列发送' },
  { id: 'steer' as const, name: '插话', accessibilityLabel: '立即插话' },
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
  low: '轻量',
  med: '标准',
  high: '主力',
  xhigh: '旗舰',
}

export const TIER_FULL_LABELS: Readonly<Record<Tier, string>> = {
  low: '轻量 (Low)',
  med: '标准 (Med)',
  high: '主力 (High)',
  xhigh: '旗舰 (XHigh)',
}

export const ULTRA_ROLE_LABELS: ReadonlyArray<readonly [UltraRole, string]> = [
  ['main', '主对话'],
  ['lead', '协调代理'],
  ['one_shot', '单次子代理'],
  ['resident', '常驻子代理'],
  ['review', '审查代理'],
]

// ── Telemetry & Context Microcopy Glossary (single source of truth across HUD, HoverCard & Inspector) ─

export const TELEMETRY_COPY = {
  contextTitle: '上下文容量',
  contextUsed: '当前占用',
  contextSource: '统计口径',
  handoffSoftRemind: '换窗提醒',
  handoffAutoRollover: '自动换窗',
  cacheTitle: '提示词缓存',
  cacheShortPrefix: '缓存',
  cacheHitRate: '缓存命中率',
  cacheRemainingTtl: '剩余有效期',
  cacheWarm: '缓存就绪',
  cacheActive: '缓存保活',
  cacheExpired: '缓存已过期',
  cacheExpiredShort: '缓存过期',
  cacheNone: '暂无缓存',
  tokensTitle: '会话 Token 统计',
  turnUsageTitle: '本轮用量',
  inputTokens: '输入 Token',
  outputTokens: '输出 Token',
  cacheReadTokens: '缓存读取',
  cacheWriteTokens: '缓存写入',
  quotaFiveHour: '5 小时额度',
  quotaWeekly: '每周额度',
  quotaResetIn: '重置倒计时',
  clickForContext: '点击打开上下文详情',
  clickForReceipt: '点击查看执行回执',
} as const

export function contextSourceLabelZh(source: ContextUsage['source'] | undefined): string {
  if (source === 'reported_canonical') return '接口实测'
  if (source === 'local_estimated') return '本地估算'
  return '暂无数据'
}

// ── Inspector 6 Views ────────────────────────────────────────────────────────

export const INSPECTOR_VIEW_LABELS = {
  diff: '变更',
  context: '上下文',
  jobs: '后台任务',
  agents: '子代理',
  ledger: '工作备忘',
  auto: '定时任务',
} as const

export const DIFF_LAYOUT_LABELS = [
  { id: 'unified' as const, name: '统一' },
  { id: 'split' as const, name: '并排' },
] as const

// ── Settings Sections, Presets & Upstream PR #252 Picture Styles ─────────────

export const SETTINGS_SECTION_TITLES = {
  features: '运行预设',
  tiers: '模型与档位',
  providers: '模型服务商',
  devices: '设备管理',
  appearance: '外观与通用',
  advanced: '上下文与能力',
  decision: '自动化与额度',
  mcp: 'MCP 服务',
} as const

export const PRESET_DEFINITIONS: readonly {
  readonly id: FeaturePreset
  readonly name: string
  readonly tags: readonly string[]
}[] = [
  { id: 'ultra_saver', name: '极致节省', tags: ['精简双工具', '自动交接', '输出压缩'] },
  { id: 'balanced', name: '均衡模式', tags: ['独立工具集', '自动交接', '语法预检'] },
  { id: 'vanilla_classic', name: '原生经典', tags: ['独立工具集', '完整历史', '零干预'] },
]

export const CLAUDE_CHANNELS: readonly { readonly id: ClaudeChannel; readonly name: string }[] = [
  { id: 'sdk', name: 'SDK' },
  { id: 'sdk_harness', name: 'SDK 自定义标识' },
  { id: 'interactive_cli', name: '交互式 CLI' },
]

export type PictureStyleSelection = '' | PictureStyle

export const PICTURE_STYLE_OPTIONS: readonly {
  readonly value: PictureStyleSelection
  readonly label: string
  readonly meta?: string
}[] = [
  { value: '', label: '自动' },
  { value: 'roomy', label: '宽松 (Roomy)' },
  { value: 'standard', label: '标准 (Standard)' },
  { value: 'proportional', label: '比例字体 (Proportional)', meta: '-7%' },
  { value: 'ditto', label: '省略重复前缀 (Ditto)', meta: '-11%' },
  { value: 'condensed', label: '紧凑字体 (Condensed)', meta: '-24%' },
  { value: 'compact', label: '极限压缩 (Compact)', meta: '-8%' },
]
