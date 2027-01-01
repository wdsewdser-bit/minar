import { bi } from '../theme/i18n.ts'
import { createMemo, createSignal, type JSX, Show } from 'solid-js'
import type { MinarController, SessionMeta } from '../kernel/store.ts'
import {
  COPY,
  INSPECTOR_VIEW_LABELS,
  permissionPolicyLabelZh,
  TIER_SHORT_LABELS,
} from '../theme/copy.ts'
import { Icon, type IconName } from './Icon.tsx'
import {
  Badge,
  type BadgeTone,
  Btn,
  IconBtn,
  PopoverBox,
  StatusDot,
  type StatusTone,
  WithTooltip,
} from './Primitives.tsx'

export interface ActiveDiffStats {
  readonly count: number
  readonly add: number
  readonly del: number
}

export interface SubagentCounts {
  readonly total: number
  readonly running: number
}

export interface HeaderBarProps {
  readonly controller: MinarController
  readonly view: 'chat' | 'settings'
  readonly settingsTitle?: string
  readonly isNarrow: boolean
  readonly sidebarShown: boolean
  readonly inspectorShown: boolean
  readonly activeDiffStats: ActiveDiffStats
  readonly subagentCounts: SubagentCounts
  readonly onToggleSidebar: () => void
  readonly onToggleInspector: () => void
  readonly onOpenAgentsTab: () => void
  readonly onOpenApprovalInbox: () => void
  readonly onOpenHistorySearch: () => void
  readonly onToggleFind: () => void
  readonly onFork: () => void
  readonly onRenameActive: () => void
  readonly onOpenConstraints: () => void
  readonly onReconnect: () => void
}

function HeaderMenuRow(props: {
  readonly iconName: IconName
  readonly label: string
  readonly hint?: string
  readonly badge?: string | null
  readonly badgeTone?: BadgeTone
  readonly disabled?: boolean
  readonly testID?: string
  readonly onPress: () => void
}): JSX.Element {
  return (
    <button
      type="button"
      role="menuitem"
      data-testid={props.testID}
      disabled={props.disabled}
      onClick={() => props.onPress()}
      class="minar-header-menu-row flex h-[30px] w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 text-left text-[13px] text-ink transition-colors hover:bg-hover-raised hover:text-title active:bg-press-raised disabled:cursor-default disabled:opacity-40"
    >
      <Icon name={props.iconName} size={14} class="text-muted" />
      <span class="min-w-0 flex-1 truncate">{props.label}</span>
      <Show when={props.badge}>
        {(b) => <Badge label={b()} tone={props.badgeTone ?? 'neutral'} />}
      </Show>
      <Show when={!props.badge && props.hint}>
        {(h) => <span class="shrink-0 text-[11px] text-muted">{h()}</span>}
      </Show>
    </button>
  )
}

export function HeaderBar(props: HeaderBarProps): JSX.Element {
  const [infoOpen, setInfoOpen] = createSignal(false)

  const activeMeta = createMemo<SessionMeta | null>(() => {
    const sid = props.controller.store.activeSessionId()
    if (!sid) return null
    const sess = props.controller.store.session(sid)
    return sess.exists() ? sess.meta() : null
  })

  const connectionInfo = createMemo<{ readonly tone: StatusTone; readonly text: string }>(() => {
    if (props.controller.recoveryPaused()) {
      return { tone: 'bad', text: bi("Recovery paused", "恢复已暂停") }
    }
    const conn = props.controller.store.connection()
    switch (conn.status) {
      case 'connected':
        return { tone: 'ok', text: bi("Connected", "已连接") }
      case 'connecting':
        return { tone: 'running', text: bi("Connecting now…", "连接中…") }
      case 'error':
        return { tone: 'bad', text: bi("Connection error", "连接异常") }
      default: {
        const offline =
          props.controller.authState().mode === 'unauthenticated' &&
          !props.controller.bootstrapping() &&
          (props.controller.store.orderedSessionIds().length > 0 ||
            props.controller.store.activeSessionId() !== null)
        return offline ? { tone: 'ok', text: bi("Local replay", "本地回放") } : { tone: 'muted', text: bi("Not connected", "未连接") }
      }
    }
  })

  const showReconnect = createMemo(
    () =>
      props.controller.recoveryPaused() || props.controller.store.connection().status === 'error',
  )

  const approvalBadge = createMemo<string | null>(() => {
    const inboxText = props.controller.approvalBadgeText()
    if (inboxText) return inboxText
    let total = 0
    for (const sid of props.controller.store.orderedSessionIds()) {
      total += props.controller.store.session(sid).meta().pendingCount
    }
    const count = Math.max(total, activeMeta()?.pendingCount ?? 0)
    return count > 0 ? String(count) : null
  })

  const modelSummary = createMemo(() => {
    const meta = activeMeta()
    if (!meta) return ''
    const tierText = TIER_SHORT_LABELS[meta.activeTier] ?? meta.activeTier
    const modelText = meta.explicitModel || meta.model
    const parts = [modelText || tierText]
    if (modelText) parts.push(tierText)
    if (meta.ultra) parts.push('Ultra')
    return parts.join(' / ')
  })

  const workspaceSummary = createMemo(() => {
    const meta = activeMeta()
    if (!meta) return ''
    return meta.workspacePath || meta.workspaceId || bi("Default workspace", "默认工作区")
  })

  const closeAnd = (fn: () => void): void => {
    setInfoOpen(false)
    fn()
  }

  return (
    <header
      data-testid="main-toolbar"
      class={`minar-main-toolbar ui-workspace-surface flex h-[44px] shrink-0 items-center justify-between gap-2 ${
        props.isNarrow ? 'px-2.5' : 'px-3.5'
      }`}
    >
      {/* Left region */}
      <div class="minar-header-left flex min-w-0 flex-1 items-center gap-1.5">
        <Show when={!props.sidebarShown}>
          <IconBtn
            testID="header-toggle-sidebar"
            iconName={props.isNarrow ? 'menu' : 'sidebar'}
            size={props.isNarrow ? 'sm' : 'md'}
            surface="paper"
            tooltip={bi("Expand sidebar (Ctrl+B)", "展开侧栏 (Ctrl+B)")}
            accessibilityLabel={bi("Show the sidebar", "展开侧栏")}
            onPress={props.onToggleSidebar}
          />
        </Show>

        <Show
          when={props.view === 'settings'}
          fallback={
            <PopoverBox
              open={infoOpen()}
              onOpenChange={setInfoOpen}
              placement="bottom-start"
              triggerClass="inline-flex min-w-0 flex-1"
              width={276}
              contentClass="flex flex-col gap-0.5 p-1.5"
              trigger={
                <button
                  type="button"
                  data-testid="header-title-trigger"
                  title={activeMeta()?.title || "Minar"}
                  aria-expanded={infoOpen()}
                  class={`minar-header-title flex h-[30px] max-w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-[7px] px-2 text-left transition-colors ${
                    infoOpen() ? 'bg-press-paper' : 'hover:bg-hover-paper active:bg-press-paper'
                  }`}
                >
                  <Show when={connectionInfo().tone !== 'ok'}>
                    <StatusDot tone={connectionInfo().tone} size={6} />
                  </Show>
                  <span class="min-w-0 flex-1 truncate text-[14px] font-semibold text-title">
                    {activeMeta()?.title || 'Minar'}
                  </span>
                  <Icon name="down" size={12} class="shrink-0 text-muted" />
                </button>
              }
            >
              <Show when={activeMeta() !== null || connectionInfo().tone !== 'ok'}>
                <div class="flex flex-col gap-1 px-2 py-1.5">
                  <Show when={activeMeta() !== null}>
                    <div class="break-words text-[13px] font-semibold text-title sm:hidden">{activeMeta()?.title}</div>
                    <div class="truncate text-[12px] font-medium text-title">{modelSummary()}</div>
                    <div class="truncate font-mono text-[11px] text-muted">
                      {workspaceSummary()}
                    </div>
                    <div class="text-[11px] text-muted">
                      {bi(`Permission policy: ${permissionPolicyLabelZh(activeMeta()?.policyId)}`, `权限策略：${permissionPolicyLabelZh(activeMeta()?.policyId)}`)}
                    </div>
                  </Show>
                  <Show when={connectionInfo().tone !== 'ok'}>
                    <div
                      data-testid="header-connection-status"
                      class="mt-1 flex items-center justify-between gap-2"
                    >
                      <span class="inline-flex items-center gap-1.5 text-[11px] font-medium text-muted">
                        <StatusDot tone={connectionInfo().tone} size={6} />
                        <span
                          class={
                            connectionInfo().tone === 'bad'
                              ? 'text-bad'
                              : connectionInfo().tone === 'running'
                                ? 'text-running'
                                : 'text-muted'
                          }
                        >
                          {connectionInfo().text}
                        </span>
                      </span>
                      <Show when={showReconnect()}>
                        <Btn
                          testID="reconnect-btn"
                          iconName="refresh"
                          variant="default"
                          size="sm"
                          label={bi("Connect again", "重新连接")}
                          onPress={() => closeAnd(props.onReconnect)}
                        />
                      </Show>
                    </div>
                  </Show>
                </div>
                <div class="mx-1 my-1 h-px bg-line" />
              </Show>

              <HeaderMenuRow
                iconName="edit"
                label={COPY.renameChat}
                disabled={activeMeta() === null}
                testID="session-popover-rename"
                onPress={() => closeAnd(props.onRenameActive)}
              />
              <HeaderMenuRow
                iconName="fork"
                label={COPY.branchChat}
                disabled={activeMeta() === null}
                testID="session-popover-fork"
                onPress={() => closeAnd(props.onFork)}
              />
              <HeaderMenuRow
                iconName="sliders"
                label={COPY.sessionInstructions}
                disabled={activeMeta() === null}
                testID="session-popover-constraints"
                onPress={() => closeAnd(props.onOpenConstraints)}
              />

              <div class="mx-1 my-1 h-px bg-line" />

              <HeaderMenuRow
                iconName="search"
                label={COPY.globalSearch}
                hint="Ctrl+Shift+F"
                testID="session-popover-history-search"
                onPress={() => closeAnd(props.onOpenHistorySearch)}
              />
              <HeaderMenuRow
                iconName="file"
                label={bi("Find in chat", "页内查找")}
                hint="Ctrl+F"
                disabled={activeMeta() === null}
                testID="session-popover-find"
                onPress={() => closeAnd(props.onToggleFind)}
              />
              <HeaderMenuRow
                iconName="shield"
                label={COPY.approvalQueue}
                badge={approvalBadge()}
                badgeTone="attn"
                testID="session-popover-approvals"
                onPress={() => closeAnd(props.onOpenApprovalInbox)}
              />
              <Show when={props.subagentCounts.total > 0}>
                <HeaderMenuRow
                  iconName="agents"
                  label={INSPECTOR_VIEW_LABELS.agents}
                  badge={
                    props.subagentCounts.running > 0
                      ? `${props.subagentCounts.running}/${props.subagentCounts.total}`
                      : String(props.subagentCounts.total)
                  }
                  badgeTone={props.subagentCounts.running > 0 ? 'running' : 'neutral'}
                  testID="session-popover-agents"
                  onPress={() => closeAnd(props.onOpenAgentsTab)}
                />
              </Show>
            </PopoverBox>
          }
        >
          <span
            data-testid="settings-header-title"
            class="min-w-0 flex-1 truncate text-[14px] font-semibold text-title"
          >
            {props.settingsTitle ?? COPY.settings}
          </span>
        </Show>
      </div>

      {/* Right region: Chat mode only, at most 2 quiet controls */}
      <Show when={props.view === 'chat'}>
        <div class="minar-header-actions flex shrink-0 items-center gap-1.5">
          <Show when={approvalBadge()}>
            {(badge) => (
              <WithTooltip text={COPY.approvalQueue}>
                <button
                  type="button"
                  data-testid="header-approval-btn"
                  aria-label={`${COPY.approvalQueue} (${badge()})`}
                  onClick={props.onOpenApprovalInbox}
                  class="inline-flex h-6 cursor-pointer items-center gap-1.5 rounded-full bg-attn-bg px-2 text-[11px] font-medium text-attn-text tabular-nums transition-opacity hover:opacity-88"
                >
                  <StatusDot tone="attn" size={6} />
                  <span>{badge()}</span>
                </button>
              </WithTooltip>
            )}
          </Show>

          <WithTooltip text={`${COPY.inspector} (Ctrl+J)`}>
            <button
              type="button"
              data-testid="toggle-inspector"
              aria-label={COPY.inspector}
              aria-pressed={props.inspectorShown}
              onClick={props.onToggleInspector}
              class={`inline-flex h-7 min-w-7 cursor-pointer items-center justify-center gap-1.5 rounded-[7px] px-2 transition-colors ${
                props.inspectorShown
                  ? 'bg-press-paper text-title'
                  : 'text-muted hover:bg-hover-paper hover:text-title'
              }`}
            >
              <Show when={!props.isNarrow && props.activeDiffStats.count > 0}>
                <span class="inline-flex items-center gap-1 font-mono text-[11px] font-medium tabular-nums">
                  <span class="text-diff-add">{`+${props.activeDiffStats.add}`}</span>
                  <span class="text-diff-del">{`-${props.activeDiffStats.del}`}</span>
                </span>
              </Show>
              <Icon name="panel" size={15} />
            </button>
          </WithTooltip>
        </div>
      </Show>
    </header>
  )
}
