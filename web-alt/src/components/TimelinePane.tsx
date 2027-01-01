import { bi } from '../theme/i18n.ts'
import { timelineNoticeText } from './timelineNotice.ts'
import { createVirtualizer } from '@tanstack/solid-virtual'
import { createEffect, createMemo, createSignal, For, type JSX, onCleanup, onMount, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import { createTimelineModel, type TimelineRow } from '../kernel/timelineModel.ts'
import { Icon } from './Icon.tsx'
import { IconBtn } from './Primitives.tsx'
import { type TimelineRevertTarget, TimelineRowView } from './TimelineRows.tsx'

const STARTER_PROMPTS: readonly string[] = [bi('Map the project structure','梳理项目结构'),bi('Review recent changes','检查近期改动'),bi('Investigate a build error','定位构建报错')]

function shortWorkspaceName(pathDisplay: string): string {
  const cleaned = pathDisplay.trim().replace(/[\\/]+$/, '')
  if (!cleaned) return pathDisplay
  const parts = cleaned.split(/[\\/]/)
  return parts[parts.length - 1] ?? cleaned
}

function toolMatchesQuery(
  tool: { readonly displayName: string; readonly rationale: string },
  lowerQuery: string,
): boolean {
  return (
    tool.displayName.toLowerCase().includes(lowerQuery) ||
    tool.rationale.toLowerCase().includes(lowerQuery)
  )
}

function segmentMatchesQuery(
  seg: Extract<TimelineRow, { kind: 'turn' }>['segments'][number],
  lowerQuery: string,
): boolean {
  if (seg.kind === 'text' || seg.kind === 'report' || seg.kind === 'reasoning') {
    return seg.text.toLowerCase().includes(lowerQuery)
  }
  if (seg.kind === 'tool') return toolMatchesQuery(seg.tool, lowerQuery)
  if (seg.kind === 'group') return seg.tools.some((t) => toolMatchesQuery(t, lowerQuery))
  return false
}

function rowMatchesQuery(row: TimelineRow, lowerQuery: string): boolean {
  switch (row.kind) {
    case 'user':
    case 'notification':
      return row.message.text.toLowerCase().includes(lowerQuery)
    case 'assistant':
      return (
        row.cleanText.toLowerCase().includes(lowerQuery) ||
        (row.message.reasoning?.toLowerCase().includes(lowerQuery) ?? false)
      )
    case 'turn':
      return (
        row.segments.some((seg) => segmentMatchesQuery(seg, lowerQuery)) ||
        (row.footerMessage?.text.toLowerCase().includes(lowerQuery) ?? false)
      )
    case 'live':
      return false
  }
}

function EmptyTimeline(props: {
  readonly controller: MinarController
  readonly hasSession: boolean
  readonly onStarterPrompt?: (text: string) => void
}): JSX.Element {
  const [selectedWorkspaceId, setSelectedWorkspaceId] = createSignal<string | null>(null)
  const workspaces = () => props.controller.store.workspaces()

  const effectiveWorkspaceId = createMemo(() => {
    const picked = selectedWorkspaceId()
    const list = workspaces()
    if (picked && list.some((w) => w.workspace_id === picked)) return picked
    return list[0]?.workspace_id ?? null
  })

  const handlePickStarter = (promptText: string): void => {
    if (!props.hasSession && props.controller.store.connection().status === 'connected') {
      const wsId = effectiveWorkspaceId()
      if (wsId) {
        void props.controller
          .createSession({ workspace_id: wsId, title: promptText, policy_id: 'default' })
          .catch(() => undefined)
      }
    }
    props.onStarterPrompt?.(promptText)
  }

  return (
    <div class="ui-workspace-surface flex min-h-0 flex-1 flex-col items-center justify-center overflow-y-auto p-8">
      <div class="flex w-full max-w-[520px] flex-col items-center gap-[18px]">
        <h2 class="m-0 text-center font-prose text-[24px] font-semibold leading-8 text-title">
          {bi('What shall we work on today?','今天想推进哪一项？')}
        </h2>

        <Show when={!props.hasSession && workspaces().length > 0}>
          <div
            data-testid="empty-workspace-chips"
            class="flex flex-wrap items-center justify-center gap-1.5"
          >
            <For each={workspaces()}>
              {(ws) => {
                const selected = (): boolean => effectiveWorkspaceId() === ws.workspace_id
                return (
                  <button
                    type="button"
                    data-testid={`empty-workspace-${ws.workspace_id}`}
                    aria-pressed={selected()}
                    onClick={() => setSelectedWorkspaceId(ws.workspace_id)}
                    class={`inline-flex h-[26px] cursor-pointer items-center gap-1.5 rounded-full border px-2.5 text-[12px] transition-colors ${
                      selected()
                        ? 'border-accent bg-picked font-medium text-title'
                        : 'border-line text-muted hover:bg-hover-paper'
                    }`}
                  >
                    <span
                      class={`h-1.5 w-1.5 rounded-full ${selected() ? 'bg-accent' : 'bg-edge'}`}
                    />
                    <span>{shortWorkspaceName(ws.path_display)}</span>
                  </button>
                )
              }}
            </For>
          </div>
        </Show>

        <div class="flex flex-wrap items-center justify-center gap-2">
          <For each={STARTER_PROMPTS}>
            {(prompt) => (
              <button
                type="button"
                onClick={() => handlePickStarter(prompt)}
                class="cursor-pointer rounded-full border border-line bg-transparent px-3.5 py-1.5 text-[13px] text-ink transition-colors hover:border-edge hover:bg-hover-paper active:bg-press-paper"
              >
                {prompt}
              </button>
            )}
          </For>
        </div>
      </div>
    </div>
  )
}

export interface TimelinePaneProps {
  readonly controller: MinarController
  readonly onStarterPrompt?: (text: string) => void
  readonly findOpen?: boolean
  readonly onCloseFind?: () => void
  readonly onForkMessage?: (seq: string) => void
  readonly onRevertMessage?: (msg: TimelineRevertTarget) => void
  readonly onOpenSubagent?: (childId: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
}

const EMPTY_MATCHES: readonly number[] = []

interface VirtualizedTimelineProps {
  readonly sessionId: string
  readonly controller: MinarController
  readonly rows: () => readonly TimelineRow[]
  readonly sessionNotices: () => readonly string[]
  readonly hasOlderHistory: () => boolean
  readonly isSessionRunning: () => boolean
  readonly pinnedMessageIds: () => ReadonlySet<string>
  readonly findOpen?: boolean
  readonly onCloseFind?: () => void
  readonly onForkMessage?: (seq: string) => void
  readonly onRevertMessage?: (msg: TimelineRevertTarget) => void
  readonly onOpenSubagent?: (childId: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
}

function VirtualizedTimeline(props: VirtualizedTimelineProps): JSX.Element {
  const [loadingOlder, setLoadingOlder] = createSignal(false)
  const [following, setFollowing] = createSignal(true)
  const [findQuery, setFindQuery] = createSignal('')
  const [findIndex, setFindIndex] = createSignal(0)

  let scrollEl: HTMLDivElement | undefined
  let findInputEl: HTMLInputElement | undefined
  let lastScrollTop = 0
  let userScrollUntil = 0
  let draggingScrollbar = false
  // Opening a disclosure is a deliberate reading action even at the bottom.
  // Do not let the next resize or scroll event yank the clicked header away.
  let readingDisclosure = false
  const markUserScroll = () => { readingDisclosure = false; userScrollUntil = performance.now() + 500 }
  const onDisclosureClick = (event: MouseEvent) => {
    if (!(event.target instanceof Element) || !event.target.closest('button[aria-expanded]')) return
    readingDisclosure = true
    setFollowing(false)
  }
  onMount(() => {
    scrollEl?.addEventListener('click', onDisclosureClick, true)
    onCleanup(() => scrollEl?.removeEventListener('click', onDisclosureClick, true))
  })
  const stopDrag = () => { draggingScrollbar = false }
  if (typeof window !== 'undefined') {
    window.addEventListener('pointerup', stopDrag)
    window.addEventListener('pointercancel', stopDrag)
    onCleanup(() => {
      window.removeEventListener('pointerup', stopDrag)
      window.removeEventListener('pointercancel', stopDrag)
    })
  }

  // Rebuild the index-to-key mapping when queued/live rows replace or reorder
  // at the same count, but not when streaming merely changes row contents.
  const itemKeys = createMemo(() => props.rows().map(row => row.id), undefined, {
    equals: (a, b) => a.length === b.length && a.every((key, i) => key === b[i]),
  })
  const itemKey = createMemo(() => {
    const keys = itemKeys()
    return (index: number) => keys[index] ?? index
  })
  const virtualizer = createVirtualizer({
    get count() {
      return props.rows().length
    },
    getScrollElement: () => scrollEl ?? null,
    estimateSize: () => 112,
    initialRect: { width: 740, height: 640 },
    overscan: 6,
    get getItemKey() { return itemKey() },
  })

  // The virtualizer may compensate resized rows above the viewport. At the
  // bottom only our follow-to-bottom logic owns the scroll position.
  virtualizer.shouldAdjustScrollPositionOnItemSizeChange = (item, _delta, instance) =>
    !following() && item.end <= (instance.scrollOffset ?? 0)

  // Use stable row IDs rather than virtualizer objects (which are indexed
  // by position). A directory replay, insertion or remeasurement can change
  // their identity without changing the message.
  const rowIndices = createMemo(() => new Map(itemKeys().map((key, index) => [key, index])))
  const visibleKeys = createMemo(() => virtualizer.getVirtualItems().map(item => itemKeys()[item.index]).filter((key): key is string => key !== undefined))
  const topSpace = () => virtualizer.getVirtualItems()[0]?.start ?? 0
  const bottomSpace = () => Math.max(0, virtualizer.getTotalSize() - (virtualizer.getVirtualItems().at(-1)?.end ?? 0))

  // Coalesced auto-follow bottom on new rows or ResizeObserver-driven height changes (zero polling).
  let scrollRafId: number | null = null
  const scheduleScrollBottom = (): void => {
    if (scrollRafId !== null || !following() || !scrollEl) return
    scrollRafId = requestAnimationFrame(() => {
      scrollRafId = null
      if (scrollEl && following()) {
        scrollEl.scrollTop = scrollEl.scrollHeight
      }
    })
  }

  onCleanup(() => {
    if (scrollRafId !== null) cancelAnimationFrame(scrollRafId)
  })

  createEffect(() => {
    const count = props.rows().length
    const totalHeight = virtualizer.getTotalSize()
    void count
    void totalHeight
    scheduleScrollBottom()
  })

  const findMatchRowIndices = createMemo<readonly number[]>(() => {
    if (!props.findOpen) return EMPTY_MATCHES
    const q = findQuery().trim().toLowerCase()
    if (!q) return EMPTY_MATCHES
    const rows = props.rows()
    const matches: number[] = []
    for (let i = 0; i < rows.length; i++) {
      if (rowMatchesQuery(rows[i], q)) matches.push(i)
    }
    return matches
  })

  const clampedFindIndex = createMemo(() => {
    const len = findMatchRowIndices().length
    if (len === 0) return -1
    const idx = findIndex()
    return ((idx % len) + len) % len
  })

  const scrollToMatch = (rowIndex: number): void => {
    if (rowIndex < 0) return
    setFollowing(false)
    virtualizer.scrollToIndex(rowIndex, { align: 'center' })
  }

  const stepFind = (delta: number): void => {
    const matches = findMatchRowIndices()
    if (matches.length === 0) return
    const nextIdx =
      (((clampedFindIndex() + delta) % matches.length) + matches.length) % matches.length
    setFindIndex(nextIdx)
    scrollToMatch(matches[nextIdx])
  }

  createEffect(() => {
    if (props.findOpen) {
      queueMicrotask(() => findInputEl?.focus())
    } else {
      setFindQuery('')
      setFindIndex(0)
    }
  })

  const jumpToBottom = (): void => {
    readingDisclosure = false
    setFollowing(true)
    if (scrollEl) {
      scrollEl.scrollTop = scrollEl.scrollHeight
    }
  }

  const findCounterText = (): string => {
    if (!findQuery().trim()) return ''
    const total = findMatchRowIndices().length
    return total === 0 ? '0/0' : `${clampedFindIndex() + 1}/${total}`
  }

  return (
    <div class="ui-workspace-surface relative flex min-h-0 flex-1 flex-col">
      {/* In-session find bar */}
      <Show when={props.findOpen}>
        <search
          data-testid="session-find-bar"
          aria-label={bi("Find in conversation","在会话内查找")}
          class="absolute top-2.5 right-4 z-10 flex items-center gap-1 rounded-[10px] border border-line bg-raised py-1 pr-1.5 pl-2.5 shadow-pop"
        >
          <Icon name="search" size={14} class="text-muted" />
          <input
            ref={findInputEl}
            type="text"
            data-testid="session-find-input"
            value={findQuery()}
            onInput={(e) => {
              setFindQuery(e.currentTarget.value)
              setFindIndex(0)
              const matches = findMatchRowIndices()
              if (matches.length > 0) scrollToMatch(matches[0])
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                stepFind(e.shiftKey ? -1 : 1)
              } else if (e.key === 'Escape') {
                e.preventDefault()
                props.onCloseFind?.()
              }
            }}
            placeholder={bi("Find messages…","查找消息…")}
            class="h-6 w-[170px] border-0 bg-transparent text-[12px] text-title placeholder:text-muted focus:outline-none"
          />
          <Show when={findCounterText()}>
            {(cnt) => (
              <span
                data-testid="session-find-count"
                class="px-1 text-[11px] text-muted tabular-nums"
              >
                {cnt()}
              </span>
            )}
          </Show>
          <IconBtn
            iconName="chevron"
            iconSize={13}
            size="sm"
            surface="raised"
            tooltip={bi("Previous match","上一个匹配")}
            testID="session-find-prev"
            accessibilityLabel={bi("Previous match","上一个匹配")}
            disabled={findMatchRowIndices().length === 0}
            onPress={() => stepFind(-1)}
          />
          <IconBtn
            iconName="down"
            iconSize={13}
            size="sm"
            surface="raised"
            tooltip={bi("Next match","下一个匹配")}
            testID="session-find-next"
            accessibilityLabel={bi("Next match","下一个匹配")}
            disabled={findMatchRowIndices().length === 0}
            onPress={() => stepFind(1)}
          />
          <IconBtn
            iconName="close"
            iconSize={13}
            size="sm"
            surface="raised"
            tooltip={bi("Close find","关闭查找")}
            testID="session-find-close"
            accessibilityLabel={bi("Close find","关闭查找")}
            onPress={() => props.onCloseFind?.()}
          />
        </search>
      </Show>

      {/* Virtualized timeline scroller */}
      <div
        ref={scrollEl}
        data-testid="timeline-list"
        onWheel={markUserScroll}
        onTouchMove={markUserScroll}
        onKeyDown={(e) => {
          if (['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', ' '].includes(e.key)) markUserScroll()
        }}
        onPointerDown={(e) => {
          // Native scrollbar dragging, including overlay scrollbars.
          if (e.target === e.currentTarget) { draggingScrollbar = true; markUserScroll() }
        }}
        onScroll={(e) => {
          const el = e.currentTarget
          const distanceFromBottom = el.scrollHeight - (el.scrollTop + el.clientHeight)
          const movedUp = el.scrollTop < lastScrollTop - 1
          lastScrollTop = el.scrollTop
          if (distanceFromBottom <= 56 && !readingDisclosure) setFollowing(true)
          else if (movedUp && (draggingScrollbar || performance.now() < userScrollUntil)) setFollowing(false)
          else if (following()) scheduleScrollBottom()
        }}
        style={{ 'overflow-anchor': 'none', 'scrollbar-gutter': 'stable' }}
        class="min-h-0 flex-1 overflow-y-auto pt-3 pb-5"
      >
        <Show when={props.hasOlderHistory()}>
          <div class="mx-auto flex w-full max-w-[740px] justify-center px-4 py-2">
            <button
              type="button"
              data-testid="load-older-history-btn"
              disabled={loadingOlder()}
              onClick={async () => {
                if (loadingOlder()) return
                setLoadingOlder(true)
                try {
                  await props.controller.loadOlderHistory(props.sessionId)
                } finally {
                  setLoadingOlder(false)
                }
              }}
              class="cursor-pointer rounded-[6px] border border-edge bg-raised px-3.5 py-1.5 text-[12px] font-medium text-title transition-colors hover:bg-hover-raised disabled:opacity-55"
            >
              {loadingOlder() ? bi('Loading older messages…','正在加载更早记录…') : bi('Load older messages','加载更早记录')}
            </button>
          </div>
        </Show>

        <div style={{ width: '100%', 'padding-top': `${topSpace()}px`, 'padding-bottom': `${bottomSpace()}px` }}>
          {/* In-flow spacers avoid compositing the entire text range on a
              changing translateY and keep adjacent rows contiguous. */}
          <For each={visibleKeys()}>
            {(id) => {
              const index = () => rowIndices().get(id)
              const row = (): TimelineRow | undefined => {
                const i = index()
                return i === undefined ? undefined : props.rows()[i]
              }
              let rowEl: HTMLDivElement | undefined
              createEffect(() => {
                const i = index()
                if (i !== undefined && rowEl) virtualizer.measureElement(rowEl)
              })
              return (
                <Show when={row()}>
                  {(_row) => (
                    <div
                      data-index={index()}
                      ref={(el) => {
                        rowEl = el
                        virtualizer.measureElement(el)
                      }}
                      style={{
                        display: 'flow-root',
                        width: '100%',
                      }}
                    >
                      <TimelineRowView
                        row={row()!}
                        sessionId={props.sessionId}
                        store={props.controller.store}
                        isSessionRunning={props.isSessionRunning}
                        isMessagePinned={(msgId) => props.pinnedMessageIds().has(msgId)}
                        onLoadDeferredTool={(seq) =>
                          void props.controller.loadDeferredToolContent(props.sessionId, seq)
                        }
                        onLoadDeferredMessage={(messageId, field) =>
                          props.controller.loadDeferredMessageContent(
                            props.sessionId,
                            messageId,
                            field,
                          )
                        }
                        onTogglePin={(messageId, pinned) =>
                          void props.controller
                            .togglePin(props.sessionId, 'message', messageId, pinned)
                            .catch(() => undefined)
                        }
                        onForkMessage={(seq) => {
                          if (props.onForkMessage) props.onForkMessage(seq)
                          else
                            void props.controller
                              .forkSession(props.sessionId, seq)
                              .catch(() => undefined)
                        }}
                        onRevertMessage={props.onRevertMessage}
                        onCancelQueuedInput={(inputId) =>
                          props.controller.cancelQueuedInput(props.sessionId,inputId).catch(()=>'unconfirmed' as const)
                        }
                        onSkipPrefetch={(callId) =>
                          void props.controller
                            .skipPrefetch(props.sessionId, callId)
                            .catch(() => undefined)
                        }
                        onOpenSubagent={props.onOpenSubagent}
                        onOpenRunReceipt={props.onOpenRunReceipt}
                        onContinueTurn={() =>
                          void props.controller
                            .sendMessage({
                              sessionId: props.sessionId,
                              text: bi('Continue','继续'),
                              delivery: 'queue',
                            })
                            .catch(() => undefined)
                        }
                      />
                    </div>
                  )}
                </Show>
              )
            }}
          </For>
        </div>

        <Show when={props.sessionNotices().length > 0}>
          <div class="mx-auto flex w-full max-w-[740px] flex-col gap-1.5 px-5 pt-2">
            <For each={props.sessionNotices()}>
              {(notice) => (
                <div class="rounded-[8px] border border-attn-border bg-attn-bg px-3 py-2 text-[12px] text-attn-text">
                  {timelineNoticeText(notice)}
                </div>
              )}
            </For>
          </div>
        </Show>
      </div>

      <Show when={!following()}>
        <div class="pointer-events-none absolute inset-x-0 bottom-3.5 flex justify-center">
          <button
            type="button"
            data-testid="jump-bottom-btn"
            aria-label={bi("Back to bottom","回到底部")}
            onClick={jumpToBottom}
            class="pointer-events-auto inline-flex h-[30px] cursor-pointer items-center gap-1.5 rounded-full border border-line bg-raised px-3 text-[12px] font-medium text-title shadow-pop transition-colors hover:bg-hover-raised"
          >
            <Icon name="down" size={14} />
            <span>{bi("Back to bottom","回到底部")}</span>
          </button>
        </div>
      </Show>
    </div>
  )
}

function ActiveSessionTimeline(props: {
  readonly sessionId: string
  readonly controller: MinarController
  readonly onStarterPrompt?: (text: string) => void
  readonly findOpen?: boolean
  readonly onCloseFind?: () => void
  readonly onForkMessage?: (seq: string) => void
  readonly onRevertMessage?: (msg: TimelineRevertTarget) => void
  readonly onOpenSubagent?: (childId: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
}): JSX.Element {
  const session = props.controller.store.session(props.sessionId)
  const model = createTimelineModel(session, {
    showTurnQuota: () => props.controller.store.features().enable_turn_quota,
  })

  const hasOlderHistory = createMemo(() => Boolean(session.meta().historyBeforeSeq))
  const isSessionRunning = createMemo(() => Boolean(session.meta().activeRunId))
  const pinnedMessageIds = createMemo(() => {
    const set = new Set<string>()
    for (const item of session.pinnedItems()) {
      if (item.target_kind === 'message' && item.pinned) set.add(item.target_id)
    }
    return set
  })

  return (
    <Show
      when={model.rows().length > 0}
      fallback={
        <EmptyTimeline
          controller={props.controller}
          hasSession
          onStarterPrompt={props.onStarterPrompt}
        />
      }
    >
      <VirtualizedTimeline
        sessionId={props.sessionId}
        controller={props.controller}
        rows={model.rows}
        sessionNotices={model.sessionNotices}
        hasOlderHistory={hasOlderHistory}
        isSessionRunning={isSessionRunning}
        pinnedMessageIds={pinnedMessageIds}
        findOpen={props.findOpen}
        onCloseFind={props.onCloseFind}
        onForkMessage={props.onForkMessage}
        onRevertMessage={props.onRevertMessage}
        onOpenSubagent={props.onOpenSubagent}
        onOpenRunReceipt={props.onOpenRunReceipt}
      />
    </Show>
  )
}

export function TimelinePane(props: TimelinePaneProps): JSX.Element {
  const activeSessionIds = createMemo<readonly string[]>(() => {
    const sid = props.controller.store.activeSessionId()
    return sid ? [sid] : []
  })

  return (
    <div class="ui-workspace-surface flex min-h-0 flex-1 flex-col">
      <Show
        when={activeSessionIds().length > 0}
        fallback={
          <EmptyTimeline
            controller={props.controller}
            hasSession={false}
            onStarterPrompt={props.onStarterPrompt}
          />
        }
      >
        <For each={activeSessionIds()}>
          {(sid) => (
            <ActiveSessionTimeline
              sessionId={sid}
              controller={props.controller}
              onStarterPrompt={props.onStarterPrompt}
              findOpen={props.findOpen}
              onCloseFind={props.onCloseFind}
              onForkMessage={props.onForkMessage}
              onRevertMessage={props.onRevertMessage}
              onOpenSubagent={props.onOpenSubagent}
              onOpenRunReceipt={props.onOpenRunReceipt}
            />
          )}
        </For>
      </Show>
    </div>
  )
}
