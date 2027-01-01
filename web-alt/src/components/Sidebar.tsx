import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { MinarController, SessionMeta, SystemHealthResponse } from '../kernel/store.ts'
import { serverText } from '../protocol/i18n/serverText.ts'
import { formatExactTime, relativeTime } from '../protocol/lib/format/time.ts'
import type { QuotaBucketStatus, QuotaWindow } from '../protocol/types.ts'
import { COPY, INSPECTOR_VIEW_LABELS } from '../theme/copy.ts'
import { bi } from '../theme/i18n.ts'
import { AppearanceMenu } from './AppearanceMenu.tsx'
import { BrandMark, Icon, type IconName } from './Icon.tsx'
import {
  ActionContextMenu,
  ActionMenu,
  type ActionMenuItem,
  Badge,
  Btn,
  EmptyNote,
  IconBtn,
  MeterBar,
  type MeterTone,
  PopoverBox,
  StatusDot,
  type StatusTone,
  WithTooltip,
} from './Primitives.tsx'

export interface SidebarProps {
  readonly controller: MinarController
  readonly drawer?: boolean
  readonly view?: 'chat' | 'settings'
  readonly settingsNavSlot?: JSX.Element
  readonly onBackToChat?: () => void
  readonly onClose?: () => void
  readonly onToggleSidebar?: () => void
  readonly onOpenCommandPalette?: () => void
  readonly onOpenCreateSession?: () => void
  readonly onOpenHistorySearch?: () => void
  readonly onOpenApprovalInbox?: () => void
  readonly onOpenAutomations?: () => void
  readonly onOpenSettings?: () => void
  readonly onOpenHealth?: () => void
  readonly onRenameSession?: (sessionId: string, currentTitle: string) => void
  readonly onDeleteSession?: (sessionId: string, title: string) => void
}

type GroupMode = 'time' | 'project'
type FilterPill = 'all' | 'running' | 'attn' | 'auto'

interface DisplaySessionRow {
  readonly sessionId: string
  readonly groupHeader: string | null
  readonly showProject: boolean
}

interface HealthSummary {
  readonly tone: 'attn' | 'bad'
  readonly label: string
}

const STATUS_FILTER_OPTIONS: readonly { readonly id: FilterPill; readonly label: string }[] = [
  { id: 'all', label: bi('All chats', '全部对话') },
  { id: 'running', label: bi('Running', '运行中') },
  { id: 'attn', label: bi('Awaiting approval', '待确认') },
  { id: 'auto', label: INSPECTOR_VIEW_LABELS.auto },
]

const GROUP_MODE_OPTIONS: readonly {
  readonly id: GroupMode
  readonly label: string
  readonly iconName: IconName
}[] = [
  { id: 'time', label: bi('By time', '按时间'), iconName: 'clock' },
  { id: 'project', label: bi('By project folder', '按项目目录'), iconName: 'folder' },
]

function shortWorkspaceName(pathDisplay: string | undefined): string {
  if (!pathDisplay) return ''
  const cleaned = pathDisplay.trim().replace(/[\\/]+$/, '')
  if (!cleaned) return ''
  const parts = cleaned.split(/[\\/]/)
  return parts[parts.length - 1] ?? cleaned
}

function isAutomatedMeta(meta: SessionMeta): boolean {
  return meta.origin === 'auto_makefun' || meta.origin === 'automation'
}

function sessionProjectLabel(meta: SessionMeta): string {
  const fromPath = shortWorkspaceName(meta.workspacePath)
  if (fromPath) return fromPath
  if (meta.workspaceId && meta.workspaceId !== 'default') return meta.workspaceId
  return ''
}

function timeGroupLabel(atMs: number | undefined, nowMs: number): string {
  if (!atMs || !Number.isFinite(atMs)) return bi('Earlier', '更早')
  const startOfDay = (ms: number): number => {
    const d = new Date(ms)
    return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime()
  }
  const diffDays = Math.round((startOfDay(nowMs) - startOfDay(atMs)) / 86_400_000)
  if (diffDays <= 0) return bi('Today', '今天')
  if (diffDays === 1) return bi('Yesterday', '昨天')
  if (diffDays < 7) return bi('Within 7 days', '7 天内')
  return bi('Earlier', '更早')
}

function formatQuotaWindowLabel(w: QuotaWindow): string {
  const mins = w.window_minutes
  if (typeof mins === 'number' && Number.isFinite(mins) && mins > 0) {
    if (mins % 1440 === 0) return bi(`${mins / 1440} days`, `${mins / 1440} 天`)
    if (mins % 60 === 0) return bi(`${mins / 60} hours`, `${mins / 60} 小时`)
    return bi(`${mins} min`, `${mins} 分钟`)
  }
  switch (w.id) {
    case 'five_hour':
      return bi('5 hours', '5 小时')
    case 'seven_day':
      return bi('7 days', '7 天')
    case 'seven_day_opus':
      return bi('7-day Opus', '7 天 Opus')
    case 'seven_day_sonnet':
      return bi('7-day Sonnet', '7 天 Sonnet')
    default:
      return w.id
  }
}

function formatResetTime(resetAtMs: number | null | undefined): string {
  if (!resetAtMs || !Number.isFinite(resetAtMs)) return ''
  const d = new Date(resetAtMs)
  const now = new Date()
  const hh = String(d.getHours()).padStart(2, '0')
  const mm = String(d.getMinutes()).padStart(2, '0')
  if (d.toDateString() === now.toDateString()) return bi(`Reset at ${hh}:${mm}`, `${hh}:${mm} 重置`)
  return bi(
    `Reset ${d.getMonth() + 1}/${d.getDate()} ${hh}:${mm}`,
    `${d.getMonth() + 1}/${d.getDate()} ${hh}:${mm} 重置`,
  )
}

function effectiveQuotaWindows(bucket: QuotaBucketStatus): readonly QuotaWindow[] {
  if (bucket.windows.length > 0) return bucket.windows
  const fallback: QuotaWindow[] = []
  if (bucket.five_hour && typeof bucket.five_hour.used_percent === 'number') {
    fallback.push({
      id: 'five_hour',
      used_percent: bucket.five_hour.used_percent,
      reset_at_ms: bucket.five_hour.reset_at_ms,
      window_minutes: 300,
      source: 'fallback',
      observed_at_ms: bucket.five_hour.observed_at_ms ?? bucket.observed_at_ms ?? 0,
    })
  }
  if (bucket.weekly && typeof bucket.weekly.used_percent === 'number') {
    fallback.push({
      id: 'seven_day',
      used_percent: bucket.weekly.used_percent,
      reset_at_ms: bucket.weekly.reset_at_ms,
      window_minutes: 10080,
      source: 'fallback',
      observed_at_ms: bucket.weekly.observed_at_ms ?? bucket.observed_at_ms ?? 0,
    })
  }
  return fallback
}

function worstQuotaPercent(buckets: readonly QuotaBucketStatus[]): number | null {
  let worst: number | null = null
  for (const bucket of buckets) {
    for (const w of effectiveQuotaWindows(bucket)) {
      if (typeof w.used_percent === 'number' && Number.isFinite(w.used_percent)) {
        const clamped = Math.max(0, Math.min(100, Math.round(w.used_percent)))
        worst = worst === null ? clamped : Math.max(worst, clamped)
      }
    }
  }
  return worst
}

function summarizeDegradedHealth(health: SystemHealthResponse | null): HealthSummary | null {
  if (!health) return null
  const volumes = Array.isArray(health.disks?.volumes) ? health.disks.volumes : []
  const failClosed = Boolean(
    health.disks?.fail_closed || volumes.some((v) => v.status === 'critical'),
  )
  const warnDisk = Boolean(
    health.disks?.warning_below_threshold ||
      volumes.some((v) => v.status === 'warning' || v.status === 'warn'),
  )
  const hotDraining = Boolean(health.hot_draining)
  const hasBlockers =
    Array.isArray(health.hot_deploy_blockers) && health.hot_deploy_blockers.length > 0
  const notReady = health.hot_deploy_ready === false || hotDraining || hasBlockers

  if (!health.ok || failClosed) {
    return {
      tone: 'bad',
      label: failClosed
        ? bi('Disk space critically low', '磁盘空间告急')
        : bi('Server status abnormal', '服务状态异常'),
    }
  }
  if (warnDisk) return { tone: 'attn', label: bi('Disk space low', '磁盘空间偏紧') }
  if (notReady)
    return {
      tone: 'attn',
      label: hotDraining
        ? bi('Server update in progress', '服务更新切换中')
        : bi('Update ready', '更新待绪'),
    }
  return null
}

function quotaMeterTone(pct: number): MeterTone {
  if (pct >= 90) return 'bad'
  if (pct >= 75) return 'attn'
  return 'accent'
}

function SidebarActionRow(props: {
  readonly iconName: IconName
  readonly label: string
  readonly tooltip?: string
  readonly testID?: string
  readonly onPress?: () => void
}): JSX.Element {
  return (
    <WithTooltip text={props.tooltip} placement="right">
      <button
        type="button"
        data-testid={props.testID}
        onClick={() => props.onPress?.()}
        class="group flex h-8 w-full cursor-pointer items-center gap-2 rounded-[7px] px-2 text-left text-[13px] font-medium text-ink transition-colors hover:bg-hover-frame hover:text-title active:bg-press-frame"
      >
        <Icon name={props.iconName} size={14} class="text-muted group-hover:text-title" />
        <span class="min-w-0 flex-1 truncate">{props.label}</span>
      </button>
    </WithTooltip>
  )
}

function PopoverMenuRow(props: {
  readonly label: string
  readonly iconName?: IconName
  readonly count?: number | string | null
  readonly countTone?: 'muted' | 'attn'
  readonly checked?: boolean
  readonly testID?: string
  readonly onPress: () => void
}): JSX.Element {
  const countText = (): string | null => {
    const raw = props.count
    if (raw === undefined || raw === null || raw === '' || raw === 0) return null
    return String(raw)
  }

  return (
    <button
      type="button"
      role="menuitem"
      data-testid={props.testID}
      onClick={() => props.onPress()}
      class="flex h-7 w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 text-left text-[12px] transition-colors hover:bg-hover-raised active:bg-press-raised"
    >
      <Show when={props.iconName}>
        {(name) => (
          <Icon name={name()} size={13} class={props.checked ? 'text-title' : 'text-muted'} />
        )}
      </Show>
      <span
        class={`min-w-0 flex-1 truncate ${props.checked ? 'font-medium text-title' : 'text-ink'}`}
      >
        {props.label}
      </span>
      <Show when={countText()}>
        {(c) =>
          props.countTone === 'attn' ? (
            <Badge label={c()} tone="attn" />
          ) : (
            <span class="shrink-0 text-[11px] text-muted tabular-nums">{c()}</span>
          )
        }
      </Show>
      <Show when={props.checked !== undefined}>
        <span class="flex w-3.5 shrink-0 items-center justify-center">
          <Show when={props.checked}>
            <Icon name="check" size={13} class="text-accent" />
          </Show>
        </span>
      </Show>
    </button>
  )
}

function SessionRowItem(props: {
  readonly sessionId: string
  readonly controller: MinarController
  readonly showProject: boolean
  readonly archived?: boolean
  readonly onClose?: () => void
  readonly onRenameSession?: (sessionId: string, currentTitle: string) => void
  readonly onDeleteSession?: (sessionId: string, title: string) => void
}): JSX.Element {
  const sessionSig = props.controller.store.session(props.sessionId)
  const [menuOpen, setMenuOpen] = createSignal(false)

  const isActive = createMemo(() => props.controller.store.activeSessionId() === props.sessionId)
  const projectLabel = createMemo(() => sessionProjectLabel(sessionSig.meta()))
  const online = () => props.controller.store.connection().status === 'connected'
  const running = () => sessionSig.meta().activeRunId !== null
  const lastActivity = () => sessionSig.meta().lastActivityAtMs
  const titleText = createMemo(() => sessionSig.meta().title || bi('Untitled chat', '未命名对话'))

  const buildMenuItems = (prefix: string): readonly ActionMenuItem[] => {
    const meta = sessionSig.meta()
    const items: ActionMenuItem[] = [
      {
        id: 'rename',
        label: COPY.renameChat,
        iconName: 'edit',
        disabled: !props.onRenameSession || !online(),
        testID: `${prefix}-rename-${props.sessionId}`,
        onSelect: () => props.onRenameSession?.(props.sessionId, sessionSig.meta().title),
      },
      {
        id: 'fork',
        label: COPY.branchChat,
        iconName: 'fork',
        disabled: !online(),
        testID: `${prefix}-fork-${props.sessionId}`,
        onSelect: () => void props.controller.forkSession(props.sessionId).catch(() => undefined),
      },
      {
        id: 'archive',
        label: meta.archived ? bi('Take out of the archive', '取消归档') : bi('Archive', '归档'),
        iconName: 'archive',
        disabled: !online() || (!meta.archived && running()),
        testID: `${prefix}-archive-${props.sessionId}`,
        onSelect: () =>
          void props.controller
            .updateSession(props.sessionId, { archived: !sessionSig.meta().archived })
            .catch(() => undefined),
      },
    ]
    if (props.controller.canManage()) {
      items.push({
        id: 'delete',
        label: COPY.deleteChat,
        iconName: 'trash',
        destructive: true,
        disabled: !online() || running(),
        separatorBefore: true,
        testID: `${prefix}-delete-${props.sessionId}`,
        onSelect: () => {
          if (props.onDeleteSession) {
            props.onDeleteSession(props.sessionId, sessionSig.meta().title)
          } else {
            void props.controller.deleteSession(props.sessionId).catch(() => undefined)
          }
        },
      })
    }
    return items
  }

  return (
    <ActionContextMenu items={buildMenuItems('session-ctx')} minWidth={160}>
      <div
        class={`group/row flex items-center gap-1 rounded-[7px] py-[3px] pr-1 pl-2 transition-colors ${
          (props.showProject && projectLabel().length > 0) ||
          lastActivity() ||
          sessionSig.meta().subagentCount
            ? 'min-h-[38px]'
            : 'min-h-[30px]'
        } ${
          isActive() ? 'bg-press-frame' : menuOpen() ? 'bg-hover-frame' : 'hover:bg-hover-frame'
        }`}
      >
        <button
          type="button"
          data-testid={`session-row-${props.sessionId}`}
          data-running={running() ? 'true' : 'false'}
          aria-current={isActive() ? 'page' : undefined}
          title={
            lastActivity()
              ? bi(
                  `Last active: ${formatExactTime(lastActivity()!)}`,
                  `最后活动：${formatExactTime(lastActivity()!)}`,
                )
              : undefined
          }
          onClick={() => {
            void props.controller.selectSession(props.sessionId, sessionSig.meta().title)
            props.onClose?.()
          }}
          class="flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 py-0.5 text-left"
        >
          <Show
            when={sessionSig.meta().pendingCount > 0}
            fallback={
              <Show when={sessionSig.meta().activeRunId !== null}>
                <StatusDot tone="running" size={6} />
              </Show>
            }
          >
            <StatusDot tone="attn" size={6} />
          </Show>
          <div class="min-w-0 flex-1">
            <div
              class={`truncate text-[13px] leading-[18px] ${
                isActive() ? 'font-medium text-title' : props.archived ? 'text-muted' : 'text-ink'
              }`}
            >
              <Show when={isAutomatedMeta(sessionSig.meta())}>
                <span
                  data-testid={`session-origin-${props.sessionId}`}
                  title={bi('Session of a scheduled task', '定时任务会话')}
                  class="mr-1 inline-flex shrink-0 items-center rounded-[4px] bg-attn-bg px-1 text-[10px] font-medium text-attn-text"
                >
                  {bi('Automatic', '自动')}
                </span>
              </Show>
              {titleText()}
            </div>
            <Show
              when={
                (props.showProject && projectLabel().length > 0) ||
                lastActivity() ||
                sessionSig.meta().subagentCount ||
                props.archived
              }
            >
              <div class="flex min-w-0 items-center gap-1.5 truncate text-[11px] leading-[14px] text-muted">
                <Show when={props.archived}>
                  <span class="shrink-0">{COPY.archive}</span>
                </Show>
                <Show when={props.showProject && projectLabel()}>
                  {(name) => <span class="min-w-0 truncate">{name()}</span>}
                </Show>
                <Show when={sessionSig.meta().subagentCount > 0}>
                  <span class="shrink-0" title={INSPECTOR_VIEW_LABELS.agents}>
                    {bi(
                      `${sessionSig.meta().subagentCount} ${sessionSig.meta().subagentCount === 1 ? 'agent' : 'agents'}`,
                      `${sessionSig.meta().subagentCount} 子代理`,
                    )}
                  </span>
                </Show>
                <Show when={lastActivity()}>
                  {(at) => <span class="ml-auto shrink-0">{relativeTime(at(), Date.now())}</span>}
                </Show>
              </div>
            </Show>
          </div>
        </button>

        <Show when={sessionSig.meta().pendingCount > 0 && !menuOpen()}>
          <Badge
            label={String(sessionSig.meta().pendingCount)}
            tone="attn"
            class="group-hover/row:hidden"
          />
        </Show>

        <div
          class={
            isActive() || menuOpen()
              ? 'flex shrink-0'
              : 'hidden shrink-0 group-hover/row:flex group-focus-within/row:flex max-sm:flex'
          }
        >
          <ActionMenu
            items={buildMenuItems('session-action')}
            placement="bottom-end"
            minWidth={160}
            open={menuOpen()}
            onOpenChange={setMenuOpen}
            trigger={
              <IconBtn
                iconName="more"
                size="sm"
                surface="frame"
                active={menuOpen()}
                testID={`session-more-${props.sessionId}`}
                accessibilityLabel={bi(`Chat actions: ${titleText()}`, `对话操作：${titleText()}`)}
                class="h-[22px] w-[22px]"
              />
            }
          />
        </div>
      </div>
    </ActionContextMenu>
  )
}

function QuotaStrip(props: { readonly controller: MinarController }): JSX.Element {
  const [open, setOpen] = createSignal(false)
  const [refreshing, setRefreshing] = createSignal(false)

  const buckets = (): readonly QuotaBucketStatus[] => props.controller.store.quotaBuckets()
  const peak = createMemo(() => worstQuotaPercent(buckets()))

  const handleRefresh = async (): Promise<void> => {
    if (refreshing()) return
    setRefreshing(true)
    try {
      await props.controller.refreshUsage(true)
    } catch {
      // Surfacing via store notices if needed.
    } finally {
      setRefreshing(false)
    }
  }

  return (
    <PopoverBox
      open={open()}
      onOpenChange={setOpen}
      placement="top-start"
      width={268}
      contentClass="flex flex-col gap-2.5 p-3"
      trigger={
        <button
          type="button"
          data-testid="sidebar-quota-trigger"
          aria-expanded={open()}
          class={`flex h-7 w-full cursor-pointer items-center gap-2 rounded-[7px] px-2 transition-colors ${
            open() ? 'bg-press-frame' : 'hover:bg-hover-frame active:bg-press-frame'
          }`}
        >
          <span class="shrink-0 text-[12px] font-medium text-muted">{bi('Quota', '配额')}</span>
          <MeterBar
            value={peak() ?? 0}
            tone={peak() !== null ? quotaMeterTone(peak() ?? 0) : 'muted'}
            height={4}
            accessibilityLabel={bi('Quota usage', '配额使用率')}
          />
          <span
            class={`shrink-0 text-[11px] font-medium tabular-nums ${
              (peak() ?? 0) >= 90
                ? 'text-bad'
                : (peak() ?? 0) >= 75
                  ? 'text-attn-text'
                  : 'text-muted'
            }`}
          >
            {peak() !== null ? `${peak()}%` : '—'}
          </span>
        </button>
      }
    >
      <div class="flex items-center justify-between gap-2">
        <span class="text-[13px] font-semibold text-title">{bi('Quota usage', '配额用量')}</span>
        <Btn
          iconName="refresh"
          label={refreshing() ? bi('Refreshing…', '刷新中…') : bi('Refresh quota', '刷新配额')}
          size="sm"
          variant="ghost"
          surface="raised"
          disabled={refreshing()}
          testID="quota-refresh-btn"
          onPress={() => void handleRefresh()}
        />
      </div>
      <div class="flex flex-col gap-2.5">
        <For each={buckets()}>
          {(bucket) => (
            <div class="flex flex-col gap-1.5">
              <div class="truncate text-[12px] font-medium text-title">
                {serverText(bucket.label || bucket.quota_bucket_id)}
              </div>
              <Show
                when={effectiveQuotaWindows(bucket).length > 0}
                fallback={
                  <div class="text-[11px] text-muted">
                    {bucket.unavailable_reason
                      ? serverText(bucket.unavailable_reason)
                      : bi('No quota data', '暂无配额数据')}
                  </div>
                }
              >
                <For each={effectiveQuotaWindows(bucket)}>
                  {(win) => {
                    const pct = (): number | null =>
                      typeof win.used_percent === 'number' && Number.isFinite(win.used_percent)
                        ? Math.max(0, Math.min(100, Math.round(win.used_percent)))
                        : null
                    const resetText = (): string => formatResetTime(win.reset_at_ms)
                    return (
                      <div class="flex flex-col gap-1">
                        <div class="flex items-center justify-between gap-1.5 text-[11px]">
                          <span class="text-muted">{formatQuotaWindowLabel(win)}</span>
                          <span class="flex items-center gap-1.5 tabular-nums">
                            <Show when={resetText()}>
                              <span class="text-muted">{resetText()}</span>
                            </Show>
                            <span class="font-medium text-title">
                              {pct() !== null ? `${pct()}%` : '—'}
                            </span>
                          </span>
                        </div>
                        <MeterBar
                          value={pct() ?? 0}
                          tone={pct() !== null ? quotaMeterTone(pct() ?? 0) : 'muted'}
                          height={5}
                        />
                      </div>
                    )
                  }}
                </For>
              </Show>
            </div>
          )}
        </For>
      </div>
    </PopoverBox>
  )
}

function matchesSidebarFilters(
  meta: SessionMeta,
  activePill: FilterPill,
  lowerQuery: string,
): boolean {
  if (activePill === 'running' && meta.activeRunId === null) return false
  if (activePill === 'attn' && meta.pendingCount <= 0) return false
  if (activePill === 'auto' && !isAutomatedMeta(meta)) return false
  if (!lowerQuery) return true
  return (
    meta.title.toLowerCase().includes(lowerQuery) ||
    (meta.workspacePath ?? '').toLowerCase().includes(lowerQuery) ||
    (meta.workspaceId ?? '').toLowerCase().includes(lowerQuery) ||
    meta.session_id.toLowerCase().includes(lowerQuery)
  )
}

function groupSessionMetas(metas: readonly SessionMeta[], mode: GroupMode): DisplaySessionRow[] {
  if (mode === 'project') {
    const projectOrder = new Map<string, number>()
    const groupKey = (m: SessionMeta): string =>
      sessionProjectLabel(m) || bi('Default workspace', '默认工作区')
    for (const m of metas) {
      const key = groupKey(m)
      if (!projectOrder.has(key)) projectOrder.set(key, projectOrder.size)
    }
    const ordered = [...metas].sort(
      (a, b) => (projectOrder.get(groupKey(a)) ?? 0) - (projectOrder.get(groupKey(b)) ?? 0),
    )
    let prevGroup = ''
    return ordered.map((m) => {
      const g = groupKey(m)
      const header = g !== prevGroup ? g : null
      prevGroup = g
      return { sessionId: m.session_id, groupHeader: header, showProject: false }
    })
  }
  const nowMs = Date.now()
  let prevGroup = ''
  return metas.map((m) => {
    const g = timeGroupLabel(m.lastUserAtMs ?? m.lastActivityAtMs, nowMs)
    const header = g !== prevGroup ? g : null
    prevGroup = g
    return { sessionId: m.session_id, groupHeader: header, showProject: true }
  })
}

export function Sidebar(props: SidebarProps): JSX.Element {
  const [filterOpen, setFilterOpen] = createSignal(false)
  const [filterQuery, setFilterQuery] = createSignal('')
  const [groupMode, setGroupMode] = createSignal<GroupMode>('time')
  const [filterPill, setFilterPill] = createSignal<FilterPill>('all')
  const [showArchived, setShowArchived] = createSignal(false)

  const connectionInfo = createMemo<{ readonly tone: StatusTone; readonly text: string }>(() => {
    if (props.controller.recoveryPaused())
      return { tone: 'bad', text: bi('Recovery paused', '恢复已暂停') }
    switch (props.controller.store.connection().status) {
      case 'connected':
        return { tone: 'ok', text: bi('Connected', '已连接') }
      case 'connecting':
        return { tone: 'running', text: bi('Connecting now…', '连接中…') }
      case 'error':
        return { tone: 'bad', text: bi('Connection error', '连接异常') }
      default:
        return { tone: 'muted', text: bi('Not connected', '未连接') }
    }
  })

  const pillCounts = createMemo(() => {
    const ids = props.controller.store.orderedSessionIds()
    let running = 0
    let attn = 0
    let auto = 0
    let totalPending = 0
    for (const sid of ids) {
      const meta = props.controller.store.session(sid).meta()
      if (meta.activeRunId !== null) running += 1
      if (meta.pendingCount > 0) {
        attn += 1
        totalPending += meta.pendingCount
      }
      if (isAutomatedMeta(meta)) auto += 1
    }
    return { total: ids.length, running, attn, auto, totalPending }
  })

  const pillCount = (id: FilterPill): number => {
    const c = pillCounts()
    if (id === 'all') return c.total
    if (id === 'running') return c.running
    if (id === 'attn') return c.attn
    return c.auto
  }

  const pendingInboxCount = createMemo<string | null>(() => {
    const inboxText = props.controller.approvalBadgeText()
    if (inboxText) return inboxText
    const total = pillCounts().totalPending
    return total > 0 ? String(total) : null
  })

  const hasActiveFilter = createMemo(
    () => filterPill() !== 'all' || filterQuery().trim().length > 0,
  )

  const activeFilterSummary = createMemo(() => {
    const parts: string[] = []
    if (filterPill() !== 'all') {
      const found = STATUS_FILTER_OPTIONS.find((opt) => opt.id === filterPill())
      if (found) parts.push(found.label)
    }
    if (filterQuery().trim()) parts.push(`“${filterQuery().trim()}”`)
    return parts.join(' ')
  })

  const visibleActiveRows = createMemo<readonly DisplaySessionRow[]>(() => {
    const q = filterQuery().trim().toLowerCase()
    const activePill = filterPill()
    const metas = props.controller.store
      .orderedSessionIds()
      .map((sid) => props.controller.store.session(sid).meta())
      .filter((meta) => matchesSidebarFilters(meta, activePill, q))
    return groupSessionMetas(metas, groupMode())
  })

  // Refreshes rebuild display descriptions, not the actual conversations.
  // Preserve DOM and focus by session ID rather than object identity.
  const visibleActiveIds = createMemo(() => visibleActiveRows().map(row => row.sessionId))
  const visibleRowById = createMemo(() => new Map(visibleActiveRows().map(row => [row.sessionId, row])))

  const archivedCount = createMemo(() => props.controller.store.archivedSessionIds().length)

  const visibleArchivedIds = createMemo<readonly string[]>(() => {
    const ids = props.controller.store.archivedSessionIds()
    const q = filterQuery().trim().toLowerCase()
    if (!q) return ids
    return ids.filter((sid) => {
      const meta = props.controller.store.session(sid).meta()
      return (
        meta.title.toLowerCase().includes(q) ||
        (meta.workspacePath ?? '').toLowerCase().includes(q) ||
        meta.session_id.toLowerCase().includes(q)
      )
    })
  })

  const degradedHealth = createMemo(() => summarizeDegradedHealth(props.controller.systemHealth()))

  const emptyListLabel = createMemo(() => {
    if (filterQuery().trim()) return bi('No matching chats', '无匹配对话')
    if (filterPill() === 'running') return bi('No running chats', '暂无运行中对话')
    if (filterPill() === 'attn') return bi('No chats awaiting approval', '暂无待确认对话')
    if (filterPill() === 'auto') return bi('No scheduled-task chats', '暂无定时任务对话')
    return bi('No chats yet', '暂无对话')
  })

  const runPopoverAction = (fn: (() => void) | undefined): void => {
    setFilterOpen(false)
    props.onClose?.()
    fn?.()
  }

  return (
    <aside
      aria-label={bi('Chat navigation', '对话导航')}
      class={`flex h-full shrink-0 flex-col ${
        props.drawer
          ? 'w-[min(272px,84vw)] border-r border-line bg-frame shadow-pop'
          : 'ui-sidebar-surface w-[244px]'
      }`}
    >
      {/* Row 1: Top 44px Header */}
      <div class="flex h-[44px] shrink-0 items-center gap-2 pr-2.5 pl-3.5">
        <output
          data-testid="connection-status"
          aria-label={connectionInfo().text}
          class="flex shrink-0 items-center"
        >
          <BrandMark size={20} />
        </output>
        <span class="text-[14px] font-semibold text-title">Minar</span>

        <Show when={degradedHealth()}>
          {(h) => (
            <WithTooltip text={h().label} placement="bottom">
              <button
                type="button"
                data-testid="sidebar-health-dot"
                aria-label={h().label}
                onClick={() => {
                  props.onOpenHealth?.()
                  props.onClose?.()
                }}
                class="inline-flex cursor-pointer items-center justify-center rounded-full p-1"
              >
                <StatusDot tone={h().tone} size={6} />
              </button>
            </WithTooltip>
          )}
        </Show>

        <div class="flex-1" />

        <Show when={props.view !== 'settings'}>
          <PopoverBox
            open={filterOpen()}
            onOpenChange={setFilterOpen}
            placement="bottom-end"
            width={244}
            contentClass="flex flex-col gap-1 p-2"
            trigger={
              <IconBtn
                testID="sidebar-filter-btn"
                iconName="sliders"
                size="md"
                surface="frame"
                active={filterOpen() || hasActiveFilter()}
                tooltip={COPY.filterAndGroup}
                accessibilityLabel={COPY.filterAndGroup}
              />
            }
          >
            <div class="flex h-[30px] items-center gap-1.5 rounded-[6px] border border-edge bg-paper px-2 focus-within:border-accent">
              <Icon name="search" size={13} class="text-muted" />
              <input
                type="text"
                data-testid="sidebar-search-input"
                aria-label={bi('Filter chats', '筛选对话')}
                value={filterQuery()}
                onInput={(e) => setFilterQuery(e.currentTarget.value)}
                placeholder={bi('Filter chats…', '筛选对话…')}
                class="min-w-0 flex-1 border-0 bg-transparent text-[12px] text-title placeholder:text-muted focus:outline-none"
              />
              <Show when={filterQuery().length > 0}>
                <IconBtn
                  iconName="close"
                  size="sm"
                  surface="paper"
                  accessibilityLabel={bi('Clear filter', '清空筛选')}
                  onPress={() => setFilterQuery('')}
                  class="h-5 w-5"
                />
              </Show>
            </div>

            <div class="my-0.5 h-px bg-line" />

            <div class="flex flex-col gap-0.5">
              <For each={STATUS_FILTER_OPTIONS}>
                {(opt) => (
                  <PopoverMenuRow
                    label={opt.label}
                    count={pillCount(opt.id)}
                    checked={filterPill() === opt.id}
                    testID={`sidebar-filter-${opt.id}`}
                    onPress={() => setFilterPill(opt.id)}
                  />
                )}
              </For>
            </div>

            <div class="my-0.5 h-px bg-line" />

            <div class="flex flex-col gap-0.5">
              <For each={GROUP_MODE_OPTIONS}>
                {(opt) => (
                  <PopoverMenuRow
                    label={opt.label}
                    iconName={opt.iconName}
                    checked={groupMode() === opt.id}
                    testID={`sidebar-group-${opt.id}`}
                    onPress={() => setGroupMode(opt.id)}
                  />
                )}
              </For>
            </div>

            <div class="my-0.5 h-px bg-line" />

            <PopoverMenuRow
              label={bi('Show archived', '显示已归档')}
              iconName="archive"
              count={archivedCount()}
              checked={showArchived()}
              testID="sidebar-toggle-archived"
              onPress={() => setShowArchived((v) => !v)}
            />

            <div class="my-0.5 h-px bg-line" />

            <div class="flex flex-col gap-0.5">
              <PopoverMenuRow
                label={COPY.globalSearch}
                iconName="search"
                testID="sidebar-popover-history-search"
                onPress={() => runPopoverAction(props.onOpenHistorySearch)}
              />
              <PopoverMenuRow
                label={COPY.approvalQueue}
                iconName="shield"
                count={pendingInboxCount()}
                countTone="attn"
                testID="sidebar-popover-approvals"
                onPress={() => runPopoverAction(props.onOpenApprovalInbox)}
              />
              <PopoverMenuRow
                label={INSPECTOR_VIEW_LABELS.auto}
                iconName="clock"
                testID="sidebar-popover-automations"
                onPress={() => runPopoverAction(props.onOpenAutomations)}
              />
            </div>
          </PopoverBox>
        </Show>

        <Show when={props.drawer || props.onToggleSidebar}>
          <IconBtn
            iconName={props.drawer ? 'close' : 'sidebar'}
            size="md"
            surface="frame"
            tooltip={bi('Collapse sidebar (Ctrl+B)', '收起侧栏 (Ctrl+B)')}
            testID={props.drawer ? 'sidebar-close-btn' : 'sidebar-collapse-btn'}
            accessibilityLabel={bi('Hide the sidebar', '收起侧栏')}
            onPress={() => {
              if (props.drawer) props.onClose?.()
              else props.onToggleSidebar?.()
            }}
          />
        </Show>
      </div>

      {/* Main Content: Settings Nav OR Chat Mode */}
      <Show
        when={props.view === 'settings'}
        fallback={
          <div class="flex min-h-0 flex-1 flex-col">
            <div class="shrink-0 px-2.5 pb-1.5">
              <SidebarActionRow
                iconName="plus"
                label={COPY.newChat}
                tooltip={`${COPY.newChat} (Ctrl+Shift+O)`}
                testID="new-session-btn"
                onPress={() => {
                  props.onOpenCreateSession?.()
                  props.onClose?.()
                }}
              />
            </div>

            <Show when={hasActiveFilter()}>
              <div
                data-testid="sidebar-active-filter-bar"
                class="mx-2.5 mb-1.5 flex h-[26px] shrink-0 items-center justify-between gap-1.5 rounded-[6px] bg-hover-frame pr-1 pl-2"
              >
                <span class="truncate text-[11px] font-medium text-title">
                  {activeFilterSummary()}
                </span>
                <IconBtn
                  iconName="close"
                  size="sm"
                  surface="frame"
                  testID="sidebar-filter-clear"
                  accessibilityLabel={bi('Clear filter', '清除筛选')}
                  onPress={() => {
                    setFilterPill('all')
                    setFilterQuery('')
                  }}
                  class="h-5 w-5"
                />
              </div>
            </Show>

            <div class="min-h-0 flex-1 overflow-y-auto px-2.5 pb-2">
              <Show
                when={visibleActiveRows().length > 0}
                fallback={<EmptyNote label={emptyListLabel()} class="py-4" />}
              >
                <div class="flex flex-col gap-0.5">
                  <For each={visibleActiveIds()}>
                    {(sid, index) => {
                      const row = () => visibleRowById().get(sid)
                      return (
                        <div class="flex flex-col gap-0.5">
                          <Show when={row()?.groupHeader != null}>
                            <div
                              class={`truncate px-2 pb-0.5 text-[11px] font-medium text-muted ${
                                index() === 0 ? 'pt-1' : 'pt-3'
                              }`}
                            >
                              {row()?.groupHeader}
                            </div>
                          </Show>
                          <SessionRowItem
                            sessionId={sid}
                            controller={props.controller}
                            showProject={row()?.showProject ?? false}
                            onClose={props.onClose}
                            onRenameSession={props.onRenameSession}
                            onDeleteSession={props.onDeleteSession}
                          />
                        </div>
                      )
                    }}
                  </For>
                </div>
              </Show>

              <Show when={showArchived() && visibleArchivedIds().length > 0}>
                <div class="mt-3 flex flex-col gap-0.5">
                  <div class="flex items-center justify-between px-2 py-1 text-[11px] text-muted">
                    <span class="font-medium">{COPY.archive}</span>
                    <span class="tabular-nums">{visibleArchivedIds().length}</span>
                  </div>
                  <For each={visibleArchivedIds()}>
                    {(sid) => (
                      <SessionRowItem
                        sessionId={sid}
                        controller={props.controller}
                        showProject={false}
                        archived
                        onClose={props.onClose}
                        onRenameSession={props.onRenameSession}
                        onDeleteSession={props.onDeleteSession}
                      />
                    )}
                  </For>
                </div>
              </Show>
            </div>

            {/* Quiet Chat Footer */}
            <div class="flex shrink-0 flex-col gap-1 px-2.5 pt-1 pb-2.5">
              <Show when={degradedHealth()}>
                {(h) => (
                  <button
                    type="button"
                    data-testid="sidebar-health-btn"
                    onClick={() => {
                      props.onOpenHealth?.()
                      props.onClose?.()
                    }}
                    class={`flex h-7 w-full cursor-pointer items-center gap-2 rounded-[7px] px-2 text-left text-[12px] font-medium transition-opacity hover:opacity-90 ${
                      h().tone === 'bad' ? 'bg-bad-bg text-bad' : 'bg-attn-bg text-attn-text'
                    }`}
                  >
                    <StatusDot tone={h().tone} size={6} />
                    <span class="truncate">{h().label}</span>
                  </button>
                )}
              </Show>

              <Show when={props.controller.store.quotaBuckets().length > 0}>
                <QuotaStrip controller={props.controller} />
              </Show>

              <div class="flex items-center justify-between gap-1">
                <div class="flex min-w-0 items-center gap-0.5">
                  <Btn
                    iconName="gear"
                    label={COPY.settings}
                    variant="ghost"
                    surface="frame"
                    testID="open-settings-btn"
                    accessibilityLabel={bi('Open settings', '打开设置')}
                    class="px-2"
                    onPress={() => {
                      props.onOpenSettings?.()
                      props.onClose?.()
                    }}
                  />
                  <AppearanceMenu />
                </div>

                <WithTooltip text={`${COPY.commandPalette} (Ctrl+K)`}>
                  <button
                    type="button"
                    data-testid="sidebar-cmd-btn"
                    aria-label={COPY.commandPalette}
                    onClick={() => props.onOpenCommandPalette?.()}
                    class="inline-flex h-[26px] shrink-0 cursor-pointer items-center justify-center rounded-[6px] px-2 text-[11px] font-medium text-muted transition-colors hover:bg-hover-frame hover:text-title active:bg-press-frame"
                  >
                    Ctrl K
                  </button>
                </WithTooltip>
              </div>
            </div>
          </div>
        }
      >
        <div class="flex min-h-0 flex-1 flex-col">
          <div class="shrink-0 px-2.5 pb-1.5">
            <SidebarActionRow
              iconName="back"
              label={COPY.backToChat}
              testID="sidebar-back-to-chat"
              onPress={() => {
                props.onBackToChat?.()
                props.onClose?.()
              }}
            />
          </div>
          <div class="min-h-0 flex-1 overflow-y-auto px-2.5 pb-2.5">{props.settingsNavSlot}</div>
        </div>
      </Show>
    </aside>
  )
}
