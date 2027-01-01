import { bi } from '../theme/i18n.ts'
import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import { buildSessionDiff, type SessionDiffModel } from '../kernel/diffPatch.ts'
import type { MinarController } from '../kernel/store.ts'
import { isActiveJob } from '../protocol/features/inspector/jobs.ts'
import { COPY, DIFF_LAYOUT_LABELS } from '../theme/copy.ts'
import { type DiffLayoutMode, DiffViewer } from './DiffViewer.tsx'
import { Icon } from './Icon.tsx'
import { AgentsTab } from './inspector/AgentsTab.tsx'
import { AutoTab } from './inspector/AutoTab.tsx'
import { ContextTab } from './inspector/ContextTab.tsx'
import { JobsTab } from './inspector/JobsTab.tsx'
import { LedgerTab } from './inspector/LedgerTab.tsx'
import { INSPECTOR_TABS, type InspectorTab, isInspectorTab } from './inspector/types.ts'
import { EmptyNote, IconBtn, SegmentedControl, WithTooltip } from './Primitives.tsx'

export type { InspectorTab }
export { INSPECTOR_TABS, isInspectorTab }

export interface InspectorPanelProps {
  readonly controller: MinarController
  readonly drawer?: boolean
  readonly activeTab?: InspectorTab
  readonly onTabChange?: (tab: InspectorTab) => void
  readonly selectedSubagentId?: string | null
  readonly onSelectSubagent?: (childId: string | null) => void
  readonly onOpenRevertLatest?: () => void
  readonly onOpenSettings?: (section?: string) => void
  readonly onClose?: () => void
}

const EMPTY_DIFF: SessionDiffModel = {
  files: [],
  patch: '',
  totalAdd: 0,
  totalDel: 0,
  patchByPath: new Map(),
}

type RefreshableTab = Exclude<InspectorTab, 'diff'>

export function InspectorPanel(props: InspectorPanelProps): JSX.Element {
  const [localTab, setLocalTab] = createSignal<InspectorTab>('diff')
  const [localSubagentId, setLocalSubagentId] = createSignal<string | null>(null)
  const [diffLayout, setDiffLayout] = createSignal<DiffLayoutMode>('unified')
  const [refreshNonces, setRefreshNonces] = createSignal<Readonly<Record<RefreshableTab, number>>>({
    context: 0,
    jobs: 0,
    agents: 0,
    ledger: 0,
    auto: 0,
  })

  const bumpRefresh = (tab: RefreshableTab): void => {
    setRefreshNonces((prev) => ({ ...prev, [tab]: prev[tab] + 1 }))
  }

  const isConnected = (): boolean => props.controller.store.connection().status === 'connected'
  const hasActiveSession = (): boolean => props.controller.store.activeSessionId() !== null
  const currentTab = (): InspectorTab => props.activeTab ?? localTab()
  const resolvedSubagentId = (): string | null =>
    props.selectedSubagentId !== undefined ? props.selectedSubagentId : localSubagentId()

  const handleTabChange = (next: InspectorTab): void => {
    if (props.activeTab === undefined) setLocalTab(next)
    props.onTabChange?.(next)
  }

  const handleSelectSubagent = (childId: string | null): void => {
    if (props.selectedSubagentId === undefined) setLocalSubagentId(childId)
    props.onSelectSubagent?.(childId)
  }

  createEffect(() => {
    void props.controller.store.activeSessionId()
    if (props.selectedSubagentId === undefined) setLocalSubagentId(null)
  })

  const activeSession = createMemo(() => {
    const sid = props.controller.store.activeSessionId()
    return sid ? props.controller.store.session(sid) : null
  })
  const sessionMeta = createMemo(() => activeSession()?.meta() ?? null)

  const diff = createMemo<SessionDiffModel>(() => {
    const sess = activeSession()
    return sess ? buildSessionDiff(sess.eventsVersion().list) : EMPTY_DIFF
  })

  const hasRevertTarget = createMemo(() => {
    if (!props.onOpenRevertLatest) return false
    if ((sessionMeta()?.checkpointCount ?? 0) > 0) return true
    return (activeSession()?.messages() ?? []).some((m) => m.role === 'user')
  })

  const tabCount = (tab: InspectorTab): number => {
    switch (tab) {
      case 'diff':
        return diff().files.length
      case 'context':
        return 0
      case 'jobs':
        return (
          props.controller.jobs().filter(isActiveJob).length +
          props.controller.daemons().filter((d) => d.state === 'running').length
        )
      case 'agents': {
        const sid = props.controller.store.activeSessionId()
        const loaded = sid ? (props.controller.subagentsBySession()[sid]?.length ?? 0) : 0
        return Math.max(loaded, sessionMeta()?.subagentCount ?? 0)
      }
      case 'ledger':
        return (sessionMeta()?.ledgerCount ?? 0) + (sessionMeta()?.pinnedCount ?? 0)
      case 'auto':
        return props.controller.automations().filter((a) => a.enabled).length
    }
  }

  const refreshTab = createMemo<RefreshableTab | null>(() => {
    const cur = currentTab()
    return cur === 'diff' ? null : cur
  })

  const refreshTooltip = (): string => {
    const labels: Readonly<Record<RefreshableTab, string>> = {
      context: bi('Refresh context', '刷新上下文'),
      jobs: bi('Refresh background jobs', '刷新后台任务'),
      agents: bi('Refresh subagents', '刷新子代理'),
      ledger: bi('Refresh work notes', '刷新工作备忘'),
      auto: bi('Refresh scheduled tasks', '刷新定时任务'),
    }
    const cur = refreshTab()
    return cur ? labels[cur] : ''
  }

  return (
    <aside
      data-testid="inspector-panel"
      aria-label={COPY.inspector}
      class={`flex h-full shrink-0 flex-col border-l border-line ${
        props.drawer
          ? 'w-[min(440px,100vw)] bg-paper shadow-pop'
          : 'ui-inspector-surface relative z-10 w-[400px]'
      }`}
    >
      {/* Single 44px Toolbar: 1-Click Adaptive Icon-Pill Bar + Contextual Controls & Close */}
      <div class="minar-inspector-toolbar flex h-[44px] shrink-0 items-center justify-between gap-2 border-b border-line px-2.5">
        <div role="tablist" aria-label={bi('Inspector views', '检查器视图')} class="minar-inspector-tabs flex min-w-0 items-center gap-0.5">
          <For each={INSPECTOR_TABS}>
            {(tab) => {
              const selected = (): boolean => currentTab() === tab.id
              const count = (): number => tabCount(tab.id)
              const countText = (): string => (count() > 99 ? '99+' : String(count()))
              const tip = (): string | undefined =>
                selected() ? undefined : count() > 0 ? `${tab.label} (${count()})` : tab.label

              return (
                <WithTooltip text={tip()}>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={selected()}
                    aria-label={tab.label}
                    data-testid={`inspector-tab-${tab.id}`}
                    onClick={() => handleTabChange(tab.id)}
                    class={`minar-inspector-tab relative inline-flex cursor-pointer items-center justify-center rounded-[6px] transition-[background-color,color,transform] duration-150 active:scale-[0.96] ${
                      selected()
                        ? 'h-7 min-w-0 gap-1.5 bg-hover-paper px-2 text-title'
                        : 'h-[26px] w-[26px] shrink-0 text-muted hover:bg-hover-paper hover:text-title'
                    }`}
                  >
                    <Icon name={tab.icon} size={14} />
                    <Show when={!selected()}>
                      <span class="minar-inspector-mobile-label hidden truncate text-[10px] leading-tight">{tab.label}</span>
                    </Show>
                    <Show when={selected()}>
                      <span class="minar-inspector-desktop-label truncate text-[12px] font-medium">{tab.label}</span>
                      <Show when={count() > 0}>
                        <span class="minar-inspector-active-count shrink-0 font-mono text-[11px] font-medium text-muted tabular-nums">
                          {countText()}
                        </span>
                      </Show>
                    </Show>
                    <Show when={!selected() && count() > 0}>
                      <span class="absolute top-1 right-1 h-[5px] w-[5px] rounded-full bg-accent" />
                    </Show>
                  </button>
                </WithTooltip>
              )
            }}
          </For>
        </div>

        <div class="minar-inspector-actions flex shrink-0 items-center gap-1">
          <Show when={currentTab() === 'diff'}>
            <SegmentedControl
              options={DIFF_LAYOUT_LABELS}
              value={diffLayout()}
              onChange={setDiffLayout}
              testIDPrefix="diff-layout"
              size="sm"
            />
            <Show when={hasRevertTarget()}>
              <IconBtn
                testID="inspector-revert-btn"
                iconName="undo"
                surface="paper"
                size="sm"
                tooltip={COPY.previewRevert}
                accessibilityLabel={COPY.previewRevert}
                onPress={() => props.onOpenRevertLatest?.()}
              />
            </Show>
          </Show>

          <Show when={refreshTab()}>
            {(tab) => {
              const disabled = (): boolean =>
                !isConnected() ||
                ((tab() === 'agents' || tab() === 'ledger') && !hasActiveSession())
              return (
                <IconBtn
                  testID={`${tab()}-refresh`}
                  iconName="refresh"
                  surface="paper"
                  size="sm"
                  tooltip={refreshTooltip()}
                  accessibilityLabel={refreshTooltip()}
                  disabled={disabled()}
                  onPress={() => bumpRefresh(tab())}
                />
              )
            }}
          </Show>

          <IconBtn
            testID="inspector-close-btn"
            iconName="close"
            surface="paper"
            size="sm"
            tooltip={bi('Close inspector', '关闭检查器')}
            accessibilityLabel={bi('Close inspector', '关闭检查器')}
            onPress={() => props.onClose?.()}
          />
        </div>
      </div>

      {/* Active Tab Content */}
      <div class="min-h-0 flex-1">
        <Show when={currentTab() === 'diff'}>
          <div class="ui-panel-in h-full">
            <Show
              when={diff().files.length > 0}
              fallback={
                <div class="flex h-full items-center justify-center">
                  <EmptyNote label={bi('No file changes in this conversation', '当前对话暂无文件变更')} testID="diff-empty" />
                </div>
              }
            >
              <DiffViewer
                patch={diff().patch}
                files={diff().files}
                patchByPath={diff().patchByPath}
                layout={diffLayout()}
              />
            </Show>
          </div>
        </Show>

        <Show when={currentTab() === 'context'}>
          <div class="ui-panel-in h-full">
            <ContextTab
              controller={props.controller}
              changedFiles={diff().files.length}
              refreshNonce={refreshNonces().context}
            />
          </div>
        </Show>
        <Show when={currentTab() === 'jobs'}>
          <div class="ui-panel-in h-full">
            <JobsTab controller={props.controller} refreshNonce={refreshNonces().jobs} />
          </div>
        </Show>
        <Show when={currentTab() === 'agents'}>
          <div class="ui-panel-in h-full">
            <AgentsTab
              controller={props.controller}
              selectedSubagentId={resolvedSubagentId()}
              onSelectSubagent={handleSelectSubagent}
              refreshNonce={refreshNonces().agents}
            />
          </div>
        </Show>
        <Show when={currentTab() === 'ledger'}>
          <div class="ui-panel-in h-full">
            <LedgerTab controller={props.controller} refreshNonce={refreshNonces().ledger} />
          </div>
        </Show>
        <Show when={currentTab() === 'auto'}>
          <div class="ui-panel-in h-full">
            <AutoTab
              controller={props.controller}
              onOpenSettings={props.onOpenSettings}
              refreshNonce={refreshNonces().auto}
            />
          </div>
        </Show>
      </div>
    </aside>
  )
}
