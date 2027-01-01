import { Dialog } from '@kobalte/core/dialog'
import {
  createEffect,
  createMemo,
  createSignal,
  type JSX,
  lazy,
  onCleanup,
  Show,
  Suspense,
  untrack,
} from 'solid-js'
import { evaluateAwayNotification, formatDocumentTitle } from '../../web/src/app/awayNotify.ts'
import { ComposerDrafts } from '../../web/src/features/composer/composerDrafts.ts'
import { notifyPref } from '../../web/src/lib/prefs.ts'
import { ApprovalBanner } from './components/ApprovalBanner.tsx'
import { AuthGate } from './components/AuthGate.tsx'
import { CommandPalette } from './components/CommandPalette.tsx'
import { ComposerDock } from './components/ComposerDock.tsx'
import {
  ApprovalInboxDialog,
  HistorySearchDialog,
  RunReceiptDialog,
  type RunReceiptTarget,
} from './components/GlobalDialogs.tsx'
import { HeaderBar } from './components/HeaderBar.tsx'
import type { InspectorTab } from './components/inspector/types.ts'
import { Btn } from './components/Primitives.tsx'
import {
  CreateSessionDialog,
  DeleteSessionDialog,
  RenameSessionDialog,
  RevertDialog,
  type RevertTarget,
  SessionConstraintsDialog,
} from './components/SessionDialogs.tsx'
import { Sidebar } from './components/Sidebar.tsx'
import type { SettingsSection } from './components/settings/types.ts'
import { TimelinePane } from './components/TimelinePane.tsx'
import { buildSessionDiff } from './kernel/diffPatch.ts'
import { createMinarController, type MinarController } from './kernel/store.ts'
import { serverText } from './protocol/i18n/serverText.ts'
import { COPY, SETTINGS_SECTION_TITLES } from './theme/copy.ts'
import { bi } from './theme/i18n.ts'
import type { ModeId, PaletteId } from './theme/tokens.ts'
import { ThemeProvider, useTheme } from './theme/useTheme.tsx'
import type { WallpaperFit } from './theme/wallpaperStore.ts'

const LazyInspectorPanel = lazy(() =>
  import('./components/InspectorPanel.tsx').then((m) => ({ default: m.InspectorPanel })),
)
const LazySettingsView = lazy(() =>
  import('./components/SettingsView.tsx').then((m) => ({ default: m.SettingsView })),
)
const LazySettingsNav = lazy(() =>
  import('./components/settings/SettingsNav.tsx').then((m) => ({ default: m.SettingsNav })),
)

export interface MinarAppProps {
  readonly controller?: MinarController
  readonly autoConnect?: boolean
  readonly serverOrigin?: string
  readonly initialPalette?: PaletteId
  readonly initialMode?: ModeId
  readonly persistTheme?: boolean
  readonly initialSidebarOpen?: boolean
  readonly initialInspectorOpen?: boolean
  readonly initialView?: 'chat' | 'settings'
  readonly initialSettingsSection?: SettingsSection
  readonly initialInspectorTab?: InspectorTab
}

const NARROW_BREAKPOINT = 640
const SIDEBAR_INLINE_BREAKPOINT = 820
const INSPECTOR_INLINE_BREAKPOINT = 1120

const VALID_SETTINGS_SECTIONS: ReadonlySet<string> = new Set([
  'features',
  'tiers',
  'providers',
  'devices',
  'appearance',
  'advanced',
  'decision',
  'mcp',
])

function toSettingsSection(raw: string | undefined): SettingsSection {
  return raw && VALID_SETTINGS_SECTIONS.has(raw) ? (raw as SettingsSection) : 'features'
}

function isEditableElement(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false
  const tag = target.tagName
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target.isContentEditable
}

function WallpaperBackdrop(props: {
  readonly url: string
  readonly fit: WallpaperFit
  readonly posX: number
  readonly posY: number
  readonly blurPx: number
  readonly scrimOpacity: number
}): JSX.Element {
  return (
    <div
      data-testid="wallpaper-layer"
      aria-hidden="true"
      class="pointer-events-none absolute inset-0 z-0 overflow-hidden"
    >
      <div
        data-testid="wallpaper-image"
        style={{
          'background-image': `url("${props.url}")`,
          'background-size': props.fit,
          'background-position': `${props.posX}% ${props.posY}%`,
          'background-repeat': 'no-repeat',
          filter: props.blurPx > 0 ? `blur(${props.blurPx}px)` : undefined,
          transform: props.blurPx > 0 ? 'scale(1.04)' : undefined,
        }}
        class="absolute inset-0 transition-[filter,transform] duration-200"
      />
      <div
        data-testid="wallpaper-scrim"
        style={{
          'background-color': 'var(--ui-paper)',
          opacity: String(props.scrimOpacity),
        }}
        class="absolute inset-0 transition-opacity duration-200"
      />
    </div>
  )
}

function MinarShell(props: {
  readonly controller: MinarController
  readonly autoConnect: boolean
  readonly serverOrigin?: string
  readonly initialSidebarOpen: boolean
  readonly initialInspectorOpen: boolean
  readonly initialView: 'chat' | 'settings'
  readonly initialSettingsSection: SettingsSection
  readonly initialInspectorTab: InspectorTab
}): JSX.Element {
  const theme = useTheme()
  const composerDrafts = new ComposerDrafts()
  const activeDraftSession = () => props.controller.store.activeSessionId() ?? undefined
  const draft = () => composerDrafts.get(activeDraftSession())
  const setDraft = (value: string) => composerDrafts.set(activeDraftSession(), value)
  // Preserve page-only drafts on a transient disconnect; clear them and their
  // persisted copies when the user logs out or changes server/device ownership.
  const [draftOwner, setDraftOwner] = createSignal<string | undefined>()
  createEffect(() => {
    const auth = props.controller.authState()
    const conn = props.controller.store.connection()
    const previous = untrack(draftOwner)
    if (auth.mode === 'unauthenticated') {
      if (previous) {
        composerDrafts.clearOwner()
        setDraftOwner(undefined)
      }
      return
    }
    if (!conn.logEpoch || !conn.device?.id) return
    const next = JSON.stringify([conn.logEpoch, conn.device.id])
    if (previous === next) return
    if (previous) composerDrafts.clearOwner()
    let storage: Storage | undefined
    try {
      storage = window.localStorage
    } catch {
      /* unavailable */
    }
    composerDrafts.bind(storage, conn.logEpoch, conn.device.id, (message) => {
      props.controller.store.dispatch({ type: 'notice.push', message })
    })
    setDraftOwner(next)
  })
  createEffect(() => {
    const sid = activeDraftSession()
    const localEnabled = composerDrafts.localEnabled()
    if (!sid) return
    untrack(() => {
      if (localEnabled) composerDrafts.recoverLocal(sid)
      composerDrafts.moveUnassigned(sid)
    })
  })
  const localDrafts = {
    get enabled() {
      return composerDrafts.localEnabled()
    },
    set(enabled: boolean) {
      composerDrafts.enableLocal(enabled)
    },
  }
  window.addEventListener('pagehide', composerDrafts.flush)
  onCleanup(() => {
    window.removeEventListener('pagehide', composerDrafts.flush)
    composerDrafts.flush()
  })
  let unreadCount = 0
  const baseTitle = document.title
  const visibilityChanged = () => {
    if (!document.hidden) {
      unreadCount = 0
      document.title = formatDocumentTitle(baseTitle, 0)
    }
  }
  document.addEventListener('visibilitychange', visibilityChanged)
  onCleanup(() => document.removeEventListener('visibilitychange', visibilityChanged))
  onCleanup(
    props.controller.onLiveEvent((event) => {
      if (event.type === 'session.deleted' && typeof event.data.session_id === 'string')
        composerDrafts.forget(event.data.session_id)
      const decision = evaluateAwayNotification({
        event,
        hidden: document.hidden,
        notifyEnabled: notifyPref(),
        permission: typeof Notification === 'undefined' ? 'unsupported' : Notification.permission,
        sessionTitle: props.controller.store.getRawSession(event.stream_id)?.title,
      })
      if (decision?.countUnread) document.title = formatDocumentTitle(baseTitle, ++unreadCount)
      if (!decision?.shouldNotify || typeof Notification !== 'function') return
      try {
        const n = new Notification(decision.title, { body: decision.body })
        n.onclick = () => {
          window.focus()
          void props.controller.selectSession(decision.sessionId).catch(() => undefined)
          n.close()
        }
      } catch {
        /* unsupported browser */
      }
    }),
  )
  const [view, setRawView] = createSignal<'chat' | 'settings'>(props.initialView)
  const [settingsDirty, setSettingsDirty] = createSignal(false)
  const setView = (next: 'chat' | 'settings'): void => {
    if (next === 'chat' && view() === 'settings' && settingsDirty()) {
      if (
        !window.confirm(
          bi(
            'There are unsaved settings changes. Discard them and return to chat?',
            '设置中有未保存的修改，确定放弃并返回聊天？',
          ),
        )
      )
        return
      setSettingsDirty(false)
    }
    setRawView(next)
  }
  const beforeUnload = (event: BeforeUnloadEvent) => {
    if (view() === 'settings' && settingsDirty()) {
      event.preventDefault()
      event.returnValue = ''
    }
  }
  window.addEventListener('beforeunload', beforeUnload)
  onCleanup(() => window.removeEventListener('beforeunload', beforeUnload))
  const [settingsSection, setSettingsSection] = createSignal<SettingsSection>(
    props.initialSettingsSection,
  )
  const [viewportWidth, setViewportWidth] = createSignal(
    typeof window !== 'undefined' ? window.innerWidth : 1366,
  )

  const [sidebarOpen, setSidebarOpen] = createSignal(props.initialSidebarOpen)
  const [inspectorOpen, setInspectorOpen] = createSignal(props.initialInspectorOpen)
  const [inspectorTab, setInspectorTab] = createSignal<InspectorTab>(props.initialInspectorTab)
  const [selectedSubagentId, setSelectedSubagentId] = createSignal<string | null>(null)
  const [sidebarDrawer, setSidebarDrawer] = createSignal(false)
  const [inspectorDrawer, setInspectorDrawer] = createSignal(false)

  const [commandOpen, setCommandOpen] = createSignal(false)
  const [findOpen, setFindOpen] = createSignal(false)
  const [createSessionOpen, setCreateSessionOpen] = createSignal(false)
  const [approvalInboxOpen, setApprovalInboxOpen] = createSignal(false)
  const [historySearchOpen, setHistorySearchOpen] = createSignal(false)
  const [constraintsSessionId, setConstraintsSessionId] = createSignal<string | null>(null)
  const [renameTarget, setRenameTarget] = createSignal<{
    readonly sessionId: string
    readonly title: string
  } | null>(null)
  const [deleteTarget, setDeleteTarget] = createSignal<{
    readonly sessionId: string
    readonly title: string
  } | null>(null)
  const [revertTarget, setRevertTarget] = createSignal<RevertTarget | null>(null)
  const [receiptTarget, setReceiptTarget] = createSignal<RunReceiptTarget | null>(null)
  const [dismissedNoticeCount, setDismissedNoticeCount] = createSignal(0)

  let composerEl: HTMLTextAreaElement | undefined

  if (typeof window !== 'undefined') {
    const onResize = (): void => {
      setViewportWidth(window.innerWidth)
    }
    window.addEventListener('resize', onResize)
    onCleanup(() => window.removeEventListener('resize', onResize))
  }

  const isNarrow = () => viewportWidth() < NARROW_BREAKPOINT
  const canInlineSidebar = () => viewportWidth() >= SIDEBAR_INLINE_BREAKPOINT
  const canInlineInspector = () => viewportWidth() >= INSPECTOR_INLINE_BREAKPOINT
  const sidebarInline = () => canInlineSidebar() && sidebarOpen()
  const inspectorInline = () => view() === 'chat' && canInlineInspector() && inspectorOpen()
  const anySidebarShown = () => sidebarInline() || (!canInlineSidebar() && sidebarDrawer())
  const anyInspectorShown = () =>
    view() === 'chat' && (inspectorInline() || (!canInlineInspector() && inspectorDrawer()))

  const toggleSidebar = (): void => {
    if (canInlineSidebar()) setSidebarOpen((v) => !v)
    else {
      setInspectorDrawer(false)
      setSidebarDrawer((v) => !v)
    }
  }

  const toggleInspector = (): void => {
    if (view() !== 'chat') setView('chat')
    if (canInlineInspector()) setInspectorOpen((v) => !v)
    else {
      setSidebarDrawer(false)
      setInspectorDrawer((v) => !v)
    }
  }

  const openInspectorTab = (tab: InspectorTab, subagentId?: string | null): void => {
    setView('chat')
    setInspectorTab(tab)
    if (subagentId !== undefined) setSelectedSubagentId(subagentId)
    if (canInlineInspector()) setInspectorOpen(true)
    else {
      setSidebarDrawer(false)
      setInspectorDrawer(true)
    }
  }

  const openSettings = (section?: string): void => {
    if (section) setSettingsSection(toSettingsSection(section))
    setView('settings')
    setInspectorDrawer(false)
  }

  const focusComposer = (): void => {
    if (view() !== 'chat') setView('chat')
    queueMicrotask(() => composerEl?.focus())
  }

  const openLatestRevert = (): void => {
    const sid = props.controller.store.activeSessionId()
    if (!sid) return
    const raw = props.controller.store.getRawSession(sid)
    if (!raw) return
    const userMsgs = raw.messages.filter((m) => m.role === 'user')
    const lastUser = userMsgs[userMsgs.length - 1]
    if (!lastUser) return
    setRevertTarget({
      sessionId: sid,
      messageId: lastUser.message_id,
      turn: userMsgs.length,
      text: lastUser.text,
    })
  }

  const handleFork = (fromSeq?: string): void => {
    const sid = props.controller.store.activeSessionId()
    if (!sid) return
    setView('chat')
    void props.controller.forkSession(sid, fromSeq).catch(() => undefined)
  }

  createEffect(() => {
    if (!props.autoConnect) return
    void props.controller.start(props.serverOrigin).catch(() => undefined)
    onCleanup(() => props.controller.disconnect())
  })

  createEffect(() => {
    void props.controller.store.activeSessionId()
    setSelectedSubagentId(null)
    setFindOpen(false)
  })

  // Lifetime receipts include old windows and subagents; poll separately from live context/quota.
  createEffect(() => {
    const sessionId = props.controller.store.activeSessionId()
    const connected = props.controller.store.connection().status === 'connected'
    let disposed = false
    let inFlight = false
    const refresh = async (): Promise<void> => {
      if (disposed || inFlight) return
      inFlight = true
      try {
        await props.controller.refreshLifetimeUsage()
      } catch {
        // Old servers or missing receipts are not zero usage.
      } finally {
        inFlight = false
      }
    }
    void refresh()
    const timer =
      connected && sessionId
        ? setInterval(() => {
            if (document.visibilityState !== 'hidden') void refresh()
          }, 45_000)
        : undefined
    onCleanup(() => {
      disposed = true
      if (timer !== undefined) clearInterval(timer)
    })
  })

  const handleModShortcut = (e: KeyboardEvent, lower: string): boolean => {
    if (lower === 'k') {
      setCommandOpen((v) => !v)
      return true
    }
    if (lower === 'b') {
      toggleSidebar()
      return true
    }
    if (lower === 'j' || e.key === '.') {
      toggleInspector()
      return true
    }
    if (e.shiftKey && lower === 'o') {
      setCreateSessionOpen(true)
      return true
    }
    if (e.shiftKey && lower === 'f') {
      setHistorySearchOpen(true)
      return true
    }
    if (!e.shiftKey && lower === 'f' && view() === 'chat') {
      setFindOpen((v) => !v)
      return true
    }
    return false
  }

  const handlePlainShortcut = (e: KeyboardEvent, lower: string): boolean => {
    if (e.altKey || isEditableElement(e.target) || commandOpen() || view() !== 'chat') {
      return false
    }
    if (e.key === '/') {
      focusComposer()
      return true
    }
    if (lower === 'i') {
      toggleInspector()
      return true
    }
    return false
  }

  // Global keyboard shortcuts
  if (typeof window !== 'undefined') {
    const onKeyDown = (e: KeyboardEvent): void => {
      const lower = e.key.toLowerCase()
      const handled =
        e.ctrlKey || e.metaKey ? handleModShortcut(e, lower) : handlePlainShortcut(e, lower)
      if (handled) e.preventDefault()
    }
    window.addEventListener('keydown', onKeyDown)
    onCleanup(() => window.removeEventListener('keydown', onKeyDown))
  }

  const activeSessionMeta = createMemo(() => {
    const sid = props.controller.store.activeSessionId()
    if (!sid) return null
    const sess = props.controller.store.session(sid)
    return sess.exists() ? sess.meta() : null
  })

  createEffect(() => {
    if (typeof document === 'undefined') return
    document.title =
      view() === 'settings'
        ? `${SETTINGS_SECTION_TITLES[settingsSection()]} - ${COPY.settings} - Minar`
        : activeSessionMeta()?.title
          ? `${activeSessionMeta()?.title} - Minar`
          : 'Minar'
  })

  const activeDiffStats = createMemo(
    () => {
      const sid = props.controller.store.activeSessionId()
      if (!sid) return { count: 0, add: 0, del: 0 }
      const diff = buildSessionDiff(props.controller.store.session(sid).eventsVersion().list)
      return { count: diff.files.length, add: diff.totalAdd, del: diff.totalDel }
    },
    undefined,
    { equals: (a, b) => a.count === b.count && a.add === b.add && a.del === b.del },
  )

  const subagentCounts = createMemo(
    () => {
      const sid = props.controller.store.activeSessionId()
      if (!sid) return { total: 0, running: 0 }
      const list = props.controller.subagentsBySession()[sid] ?? []
      const running = list.filter((item) => item.state === 'running').length
      return { total: Math.max(list.length, activeSessionMeta()?.subagentCount ?? 0), running }
    },
    undefined,
    { equals: (a, b) => a.total === b.total && a.running === b.running },
  )

  const needsAuth = createMemo(() => {
    const auth = props.controller.authState()
    const hasSessions = props.controller.store.orderedSessionIds().length > 0
    const active = props.controller.store.activeSessionId()
    if (!props.autoConnect && (hasSessions || active)) return false
    return auth.mode === 'unauthenticated' && !props.controller.bootstrapping()
  })

  const latestNotice = createMemo(() => {
    const list = props.controller.store.notices()
    return list.length > dismissedNoticeCount() ? (list[list.length - 1] ?? null) : null
  })

  const renderSidebar = (drawerMode: boolean): JSX.Element => (
    <Sidebar
      controller={props.controller}
      drawer={drawerMode}
      view={view()}
      settingsNavSlot={
        <Show when={view() === 'settings'}>
          <Suspense>
            <LazySettingsNav
              section={settingsSection()}
              onSection={(next) => {
                setSettingsSection(next)
                if (drawerMode) setSidebarDrawer(false)
              }}
            />
          </Suspense>
        </Show>
      }
      onBackToChat={() => {
        setView('chat')
        if (drawerMode) setSidebarDrawer(false)
      }}
      onClose={drawerMode ? () => setSidebarDrawer(false) : undefined}
      onToggleSidebar={toggleSidebar}
      onOpenCommandPalette={() => {
        if (drawerMode) setSidebarDrawer(false)
        setCommandOpen(true)
      }}
      onOpenCreateSession={() => {
        if (drawerMode) setSidebarDrawer(false)
        setCreateSessionOpen(true)
      }}
      onOpenHistorySearch={() => {
        if (drawerMode) setSidebarDrawer(false)
        setHistorySearchOpen(true)
      }}
      onOpenApprovalInbox={() => {
        if (drawerMode) setSidebarDrawer(false)
        setApprovalInboxOpen(true)
      }}
      onOpenAutomations={() => {
        if (drawerMode) setSidebarDrawer(false)
        openInspectorTab('auto')
      }}
      onOpenSettings={() => {
        if (drawerMode) setSidebarDrawer(false)
        if (view() === 'settings') setView('chat')
        else openSettings()
      }}
      onOpenHealth={() => {
        if (drawerMode) setSidebarDrawer(false)
        openInspectorTab('context')
      }}
      onRenameSession={(sessionId, title) => setRenameTarget({ sessionId, title })}
      onDeleteSession={(sessionId, title) => setDeleteTarget({ sessionId, title })}
    />
  )

  return (
    <div data-testid="minar-app-root" class="relative flex h-full w-full overflow-hidden bg-paper">
      <Show when={theme.wallpaperUrl() && theme.wallpaper().applyToSidebar}>
        <WallpaperBackdrop
          url={theme.wallpaperUrl() ?? ''}
          fit={theme.wallpaper().fit}
          posX={theme.wallpaper().posX}
          posY={theme.wallpaper().posY}
          blurPx={theme.wallpaper().blurPx}
          scrimOpacity={theme.wallpaper().scrimOpacity}
        />
      </Show>

      {/* Left inline sidebar */}
      <Show when={sidebarInline()}>
        <div class="relative z-10 h-full shrink-0 border-r border-line">{renderSidebar(false)}</div>
      </Show>

      {/* Center flush paper workspace */}
      <main
        data-testid="main-paper"
        class="ui-workspace-surface relative z-10 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden"
      >
        <Show when={theme.wallpaperUrl() && !theme.wallpaper().applyToSidebar}>
          <WallpaperBackdrop
            url={theme.wallpaperUrl() ?? ''}
            fit={theme.wallpaper().fit}
            posX={theme.wallpaper().posX}
            posY={theme.wallpaper().posY}
            blurPx={theme.wallpaper().blurPx}
            scrimOpacity={theme.wallpaper().scrimOpacity}
          />
        </Show>

        <div class="relative z-10 flex min-h-0 flex-1 flex-col">
          <HeaderBar
            controller={props.controller}
            view={view()}
            settingsTitle={SETTINGS_SECTION_TITLES[settingsSection()]}
            isNarrow={isNarrow()}
            sidebarShown={anySidebarShown()}
            inspectorShown={anyInspectorShown()}
            activeDiffStats={activeDiffStats()}
            subagentCounts={subagentCounts()}
            onToggleSidebar={toggleSidebar}
            onToggleInspector={toggleInspector}
            onOpenAgentsTab={() => openInspectorTab('agents')}
            onOpenApprovalInbox={() => setApprovalInboxOpen(true)}
            onOpenHistorySearch={() => setHistorySearchOpen(true)}
            onToggleFind={() => setFindOpen((v) => !v)}
            onFork={() => handleFork()}
            onRenameActive={() => {
              const meta = activeSessionMeta()
              if (meta) setRenameTarget({ sessionId: meta.session_id, title: meta.title })
            }}
            onOpenConstraints={() => {
              const sid = props.controller.store.activeSessionId()
              if (sid) setConstraintsSessionId(sid)
            }}
            onReconnect={() => void props.controller.reconnect()}
          />

          <Show when={!needsAuth()} fallback={<AuthGate controller={props.controller} />}>
            <Show
              when={view() === 'settings'}
              fallback={
                <div class="flex min-h-0 flex-1 flex-col">
                  <TimelinePane
                    controller={props.controller}
                    findOpen={findOpen()}
                    onCloseFind={() => setFindOpen(false)}
                    onStarterPrompt={(text) => {
                      setDraft(text)
                      focusComposer()
                    }}
                    onForkMessage={(seq) => handleFork(seq)}
                    onRevertMessage={(target) => setRevertTarget(target)}
                    onOpenSubagent={(childId) => openInspectorTab('agents', childId)}
                    onOpenRunReceipt={(sessionId, runId) => setReceiptTarget({ sessionId, runId })}
                  />
                  <ApprovalBanner controller={props.controller} />
                  <ComposerDock
                    controller={props.controller}
                    draft={draft}
                    setDraft={setDraft}
                    composerDrafts={composerDrafts}
                    inputRef={(el) => {
                      composerEl = el
                    }}
                    onOpenContextTab={() => openInspectorTab('context')}
                    onOpenAgentsTab={() => openInspectorTab('agents')}
                    onOpenConstraints={() => {
                      const sid = props.controller.store.activeSessionId()
                      if (sid) setConstraintsSessionId(sid)
                    }}
                    onOpenModelsSettings={() => openSettings('tiers')}
                  />
                </div>
              }
            >
              <Suspense>
                <LazySettingsView
                  controller={props.controller}
                  section={settingsSection()}
                  onSection={setSettingsSection}
                  isNarrow={!canInlineSidebar()}
                  onDirtyChange={setSettingsDirty}
                  localDrafts={draftOwner() ? localDrafts : undefined}
                />
              </Suspense>
            </Show>
          </Show>
        </div>

        {/* Non-blocking notice toast */}
        <Show when={latestNotice()}>
          {(notice) => (
            <div
              data-testid="notice-toast"
              class="ui-banner-in pointer-events-none absolute inset-x-4 bottom-4 z-30 flex justify-center"
            >
              <div class="pointer-events-auto flex max-w-[480px] items-center gap-2.5 rounded-[10px] border border-line bg-raised py-2 pr-2 pl-3.5 shadow-pop">
                <span class="min-w-0 text-[13px] text-title">{serverText(notice())}</span>
                <Btn
                  variant="ghost"
                  surface="raised"
                  size="sm"
                  label={bi('Close', '关闭')}
                  onPress={() => setDismissedNoticeCount(props.controller.store.notices().length)}
                />
              </div>
            </div>
          )}
        </Show>
      </main>

      {/* Right inline inspector */}
      <Show when={inspectorInline()}>
        <Suspense
          fallback={
            <aside class="ui-inspector-surface relative z-10 flex h-full w-[400px] shrink-0 flex-col border-l border-line" />
          }
        >
          <LazyInspectorPanel
            controller={props.controller}
            activeTab={inspectorTab()}
            onTabChange={setInspectorTab}
            selectedSubagentId={selectedSubagentId()}
            onSelectSubagent={setSelectedSubagentId}
            onOpenRevertLatest={openLatestRevert}
            onOpenSettings={openSettings}
            onClose={() => setInspectorOpen(false)}
          />
        </Suspense>
      </Show>

      {/* Narrow-screen Sidebar Drawer (Kobalte Dialog) */}
      <Dialog open={!canInlineSidebar() && sidebarDrawer()} onOpenChange={setSidebarDrawer}>
        <Dialog.Portal>
          <Dialog.Overlay class="ui-dialog-overlay fixed inset-0 z-40 bg-scrim" />
          <Dialog.Content class="ui-drawer-left fixed inset-y-0 left-0 z-50 outline-none">
            {renderSidebar(true)}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog>

      {/* Narrow-screen Inspector Drawer (Kobalte Dialog) */}
      <Dialog
        open={view() === 'chat' && !canInlineInspector() && inspectorDrawer()}
        onOpenChange={setInspectorDrawer}
      >
        <Dialog.Portal>
          <Dialog.Overlay class="ui-dialog-overlay fixed inset-0 z-40 bg-scrim" />
          <Dialog.Content class="ui-drawer-right fixed inset-y-0 right-0 z-50 outline-none">
            <Suspense
              fallback={
                <aside class="flex h-full w-[min(440px,100vw)] shrink-0 flex-col border-l border-line bg-paper shadow-pop" />
              }
            >
              <LazyInspectorPanel
                controller={props.controller}
                drawer
                activeTab={inspectorTab()}
                onTabChange={setInspectorTab}
                selectedSubagentId={selectedSubagentId()}
                onSelectSubagent={setSelectedSubagentId}
                onOpenRevertLatest={openLatestRevert}
                onOpenSettings={openSettings}
                onClose={() => setInspectorDrawer(false)}
              />
            </Suspense>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog>

      {/* Modals & Command Palette */}
      <CommandPalette
        open={commandOpen()}
        onClose={() => setCommandOpen(false)}
        controller={props.controller}
        inspectorOpen={anyInspectorShown()}
        sidebarOpen={anySidebarShown()}
        onToggleInspector={toggleInspector}
        onToggleSidebar={toggleSidebar}
        onFocusComposer={focusComposer}
        onNewSession={() => setCreateSessionOpen(true)}
        onForkSession={() => handleFork()}
        onOpenHistorySearch={() => setHistorySearchOpen(true)}
        onToggleFind={() => {
          setView('chat')
          setFindOpen((v) => !v)
        }}
        onOpenApprovalInbox={() => setApprovalInboxOpen(true)}
        onOpenSettings={() => {
          if (view() === 'settings') setView('chat')
          else openSettings()
        }}
        onOpenInspectorTab={(tab) => openInspectorTab(tab)}
      />

      <CreateSessionDialog
        open={createSessionOpen()}
        onClose={() => setCreateSessionOpen(false)}
        controller={props.controller}
      />
      <RenameSessionDialog
        open={renameTarget() !== null}
        sessionId={renameTarget()?.sessionId ?? null}
        currentTitle={renameTarget()?.title ?? ''}
        onClose={() => setRenameTarget(null)}
        controller={props.controller}
      />
      <DeleteSessionDialog
        open={deleteTarget() !== null}
        sessionId={deleteTarget()?.sessionId ?? null}
        title={deleteTarget()?.title ?? ''}
        onClose={() => setDeleteTarget(null)}
        controller={props.controller}
      />
      <RevertDialog
        open={revertTarget() !== null}
        target={revertTarget()}
        onClose={() => setRevertTarget(null)}
        controller={props.controller}
        onRestoredDraft={(text) => {
          if (!draft().trim()) setDraft(text)
          focusComposer()
        }}
      />
      <SessionConstraintsDialog
        open={constraintsSessionId() !== null}
        sessionId={constraintsSessionId()}
        onClose={() => setConstraintsSessionId(null)}
        controller={props.controller}
      />
      <ApprovalInboxDialog
        open={approvalInboxOpen()}
        onClose={() => setApprovalInboxOpen(false)}
        controller={props.controller}
        onJumpSession={(sid) => {
          setView('chat')
          void props.controller.selectSession(sid)
        }}
      />
      <HistorySearchDialog
        open={historySearchOpen()}
        sessionId={props.controller.store.activeSessionId()}
        onClose={() => setHistorySearchOpen(false)}
        controller={props.controller}
        onJumpSession={(sid) => {
          setView('chat')
          void props.controller.selectSession(sid)
        }}
      />
      <RunReceiptDialog
        open={receiptTarget() !== null}
        target={receiptTarget()}
        onClose={() => setReceiptTarget(null)}
        controller={props.controller}
      />
    </div>
  )
}

export function MinarApp(props: MinarAppProps): JSX.Element {
  const controller = props.controller ?? createMinarController({ origin: props.serverOrigin })
  const autoConnect = props.autoConnect ?? props.controller === undefined

  return (
    <ThemeProvider
      initialPalette={props.initialPalette}
      initialMode={props.initialMode}
      persist={props.persistTheme}
    >
      <MinarShell
        controller={controller}
        autoConnect={autoConnect}
        serverOrigin={props.serverOrigin}
        initialSidebarOpen={props.initialSidebarOpen ?? true}
        initialInspectorOpen={props.initialInspectorOpen ?? false}
        initialView={props.initialView ?? 'chat'}
        initialSettingsSection={props.initialSettingsSection ?? 'features'}
        initialInspectorTab={props.initialInspectorTab ?? 'diff'}
      />
    </ThemeProvider>
  )
}
