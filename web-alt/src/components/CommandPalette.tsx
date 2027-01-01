import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import { COPY, INSPECTOR_VIEW_LABELS } from '../theme/copy.ts'
import { bi } from '../theme/i18n.ts'
import { MODES, PALETTES, PROSE_FONTS } from '../theme/tokens.ts'
import { useTheme } from '../theme/useTheme.tsx'
import { Icon } from './Icon.tsx'
import { KbdHint, ModalDialog } from './Primitives.tsx'

export type InspectorTabId = 'diff' | 'context' | 'jobs' | 'agents' | 'ledger' | 'auto'

interface CommandEntryItem {
  readonly id: string
  readonly group: string
  readonly label: string
  readonly hint?: string
  readonly keywords: string
  readonly active?: boolean
  readonly run: () => void
}

export interface CommandPaletteProps {
  readonly open: boolean
  readonly onClose: () => void
  readonly controller: MinarController
  readonly inspectorOpen: boolean
  readonly sidebarOpen: boolean
  readonly onToggleInspector: () => void
  readonly onToggleSidebar: () => void
  readonly onFocusComposer: () => void
  readonly onNewSession?: () => void
  readonly onForkSession?: () => void
  readonly onOpenHistorySearch?: () => void
  readonly onToggleFind?: () => void
  readonly onOpenApprovalInbox?: () => void
  readonly onOpenSettings?: () => void
  readonly onOpenInspectorTab?: (tab: InspectorTabId) => void
}

const INSPECTOR_TABS: readonly {
  readonly id: InspectorTabId
  readonly label: string
  readonly keywords: string
}[] = [
  { id: 'diff', label: INSPECTOR_VIEW_LABELS.diff, keywords: 'diff changes patch 变更 改动 对比' },
  {
    id: 'context',
    label: INSPECTOR_VIEW_LABELS.context,
    keywords: 'context token usage 上下文 窗口',
  },
  {
    id: 'jobs',
    label: INSPECTOR_VIEW_LABELS.jobs,
    keywords: 'jobs daemons background 后台任务 守护',
  },
  {
    id: 'agents',
    label: INSPECTOR_VIEW_LABELS.agents,
    keywords: 'agents subagents team 子代理 团队',
  },
  {
    id: 'ledger',
    label: INSPECTOR_VIEW_LABELS.ledger,
    keywords: 'ledger notes pins 工作备忘 置顶',
  },
  { id: 'auto', label: INSPECTOR_VIEW_LABELS.auto, keywords: 'auto automations schedule 定时任务' },
]

function buildActionCommands(props: CommandPaletteProps): CommandEntryItem[] {
  const list: CommandEntryItem[] = []
  const activeSid = props.controller.store.activeSessionId()
  if (props.onNewSession) {
    list.push({
      id: 'action:new-session',
      group: bi('an action', '操作'),
      label: COPY.newChat,
      hint: 'Ctrl+Shift+O',
      keywords: 'new create session chat 新建 对话 会话',
      run: props.onNewSession,
    })
  }
  if (props.onForkSession || activeSid) {
    list.push({
      id: 'action:fork-session',
      group: bi('an action', '操作'),
      label: COPY.branchChat,
      keywords: 'fork branch clone session 创建分支 分支',
      run: () => {
        if (props.onForkSession) props.onForkSession()
        else void props.controller.forkSession().catch(() => undefined)
      },
    })
  }
  if (props.onOpenHistorySearch) {
    list.push({
      id: 'action:history-search',
      group: bi('an action', '操作'),
      label: COPY.globalSearch,
      hint: 'Ctrl+Shift+F',
      keywords: 'search history find global 全局搜索 历史',
      run: props.onOpenHistorySearch,
    })
  }
  if (props.onToggleFind) {
    list.push({
      id: 'action:session-find',
      group: bi('an action', '操作'),
      label: bi('Find in chat', '页内查找'),
      hint: 'Ctrl+F',
      keywords: 'find search in session 页内查找 查找',
      run: props.onToggleFind,
    })
  }
  if (props.onOpenApprovalInbox) {
    list.push({
      id: 'action:approval-inbox',
      group: bi('an action', '操作'),
      label: COPY.approvalQueue,
      hint: props.controller.approvalBadgeText() || undefined,
      keywords: 'approval permission inbox 待确认 审批',
      run: props.onOpenApprovalInbox,
    })
  }
  if (props.onOpenSettings) {
    list.push({
      id: 'action:open-settings',
      group: bi('an action', '操作'),
      label: bi('Open settings', '打开设置'),
      keywords: 'settings preferences config 设置',
      run: props.onOpenSettings,
    })
  }
  list.push(
    {
      id: 'action:toggle-sidebar',
      group: bi('an action', '操作'),
      label: props.sidebarOpen
        ? bi('Hide the sidebar', '收起侧栏')
        : bi('Show the sidebar', '展开侧栏'),
      hint: 'Ctrl+B',
      keywords: 'sidebar 侧栏 导航',
      run: () => props.onToggleSidebar(),
    },
    {
      id: 'action:toggle-inspector',
      group: bi('an action', '操作'),
      label: props.inspectorOpen
        ? bi('Close the inspector', '收起检查器')
        : bi('Open inspector', '展开检查器'),
      hint: 'Ctrl+J',
      keywords: 'inspector diff 检查器 面板',
      run: () => props.onToggleInspector(),
    },
    {
      id: 'action:focus-composer',
      group: bi('an action', '操作'),
      label: bi('Focus composer', '聚焦输入框'),
      hint: '/',
      keywords: 'composer input 输入 发送',
      run: () => props.onFocusComposer(),
    },
  )
  return list
}

function buildThemeCommands(theme: ReturnType<typeof useTheme>): CommandEntryItem[] {
  const list: CommandEntryItem[] = []
  const currentPalette = theme.palette()
  const currentMode = theme.mode()
  const currentProseFont = theme.proseFont()
  for (const p of PALETTES) {
    list.push({
      id: `palette:${p.id}`,
      group: bi('Appearance', '外观'),
      label: bi(`Switch visual style: ${p.name}`, `切换视觉风格：${p.name}`),
      keywords: `appearance theme palette style 视觉风格 ${p.id} ${p.name}`,
      active: currentPalette === p.id,
      run: () => theme.setPalette(p.id),
    })
  }
  for (const m of MODES) {
    list.push({
      id: `mode:${m.id}`,
      group: bi('Appearance', '外观'),
      label: bi(`Switch appearance mode: ${m.name}`, `切换外观模式：${m.name}`),
      keywords: `appearance mode theme 外观模式 明暗 ${m.id} ${m.name}`,
      active: currentMode === m.id,
      run: () => theme.setMode(m.id),
    })
  }
  for (const f of PROSE_FONTS) {
    list.push({
      id: `prose:${f.id}`,
      group: bi('Appearance', '外观'),
      label: bi(`Switch prose typography: ${f.name}`, `切换正文排版：${f.name}`),
      keywords: `appearance font prose 正文排版 ${f.id} ${f.name}`,
      active: currentProseFont === f.id,
      run: () => theme.setProseFont(f.id),
    })
  }
  return list
}

function buildSessionCommands(controller: MinarController): CommandEntryItem[] {
  const activeSid = controller.store.activeSessionId()
  return controller.store.orderedSessionIds().map((sid) => {
    const meta = controller.store.session(sid).meta()
    const title = meta.title || sid
    const hint =
      meta.pendingCount > 0
        ? bi(`Awaiting approval ${meta.pendingCount}`, `待确认 ${meta.pendingCount}`)
        : meta.activeRunId
          ? bi('Running', '运行中')
          : undefined
    return {
      id: `session:${sid}`,
      group: bi('Chat', '对话'),
      label: title,
      hint,
      keywords: `session chat 对话 ${title} ${sid} ${meta.workspacePath ?? ''}`,
      active: activeSid === sid,
      run: () => void controller.selectSession(sid, title),
    }
  })
}

export function CommandPalette(props: CommandPaletteProps): JSX.Element {
  const theme = useTheme()
  const [query, setQuery] = createSignal('')
  const [highlight, setHighlight] = createSignal(0)
  let inputEl: HTMLInputElement | undefined

  const commands = createMemo<readonly CommandEntryItem[]>(() => {
    const inspectorCmds: CommandEntryItem[] = props.onOpenInspectorTab
      ? INSPECTOR_TABS.map((tab) => ({
          id: `inspector:${tab.id}`,
          group: COPY.inspector,
          label: tab.label,
          keywords: `inspector tab 检查器 ${tab.label} ${tab.keywords}`,
          run: () => props.onOpenInspectorTab?.(tab.id),
        }))
      : []
    return [
      ...buildActionCommands(props),
      ...inspectorCmds,
      ...buildThemeCommands(theme),
      ...buildSessionCommands(props.controller),
    ]
  })

  const filtered = createMemo<readonly CommandEntryItem[]>(() => {
    const q = query().trim().toLowerCase()
    const all = commands()
    if (!q) return all
    const terms = q.split(/\s+/).filter(Boolean)
    return all.filter((item) => {
      const hay = `${item.label} ${item.group} ${item.keywords}`.toLowerCase()
      return terms.every((term) => hay.includes(term))
    })
  })

  const runHighlighted = (): void => {
    const items = filtered()
    if (items.length === 0) return
    const chosen = items[Math.max(0, Math.min(highlight(), items.length - 1))]
    props.onClose()
    chosen.run()
  }

  createEffect(() => {
    if (!props.open) return
    setQuery('')
    setHighlight(0)
    queueMicrotask(() => inputEl?.focus())
  })

  createEffect(() => {
    if (highlight() >= filtered().length) setHighlight(0)
  })

  return (
    <ModalDialog
      open={props.open}
      onClose={props.onClose}
      maxWidth={560}
      testID="command-palette"
      rawBody
    >
      <div class="flex flex-col">
        <div class="flex h-12 items-center gap-2.5 border-b border-line px-4">
          <Icon name="search" size={15} class="text-muted" />
          <input
            ref={inputEl}
            type="text"
            data-testid="command-palette-input"
            aria-label={bi('Type command', '输入命令')}
            value={query()}
            onInput={(e) => {
              setQuery(e.currentTarget.value)
              setHighlight(0)
            }}
            onKeyDown={(e) => {
              const len = filtered().length
              if (e.key === 'ArrowDown' && len > 0) {
                e.preventDefault()
                setHighlight((n) => (n + 1) % len)
              } else if (e.key === 'ArrowUp' && len > 0) {
                e.preventDefault()
                setHighlight((n) => (n - 1 + len) % len)
              } else if (e.key === 'Enter') {
                e.preventDefault()
                runHighlighted()
              }
            }}
            placeholder={bi(
              'Jump to a chat, switch appearance, or run an action…',
              '跳转对话、切换外观或执行操作…',
            )}
            class="h-9 min-w-0 flex-1 border-0 bg-transparent text-[14px] text-title placeholder:text-muted focus:outline-none"
          />
          <KbdHint keys={['Esc']} />
        </div>

        <div class="max-h-[360px] overflow-y-auto p-1.5">
          <Show
            when={filtered().length > 0}
            fallback={
              <div class="py-6 text-center text-[13px] text-muted">
                {bi('No matching commands', '没有匹配的命令')}
              </div>
            }
          >
            <div role="listbox" class="flex flex-col gap-0.5">
              <For each={filtered()}>
                {(item, index) => {
                  const selected = (): boolean => highlight() === index()
                  return (
                    <button
                      type="button"
                      role="option"
                      aria-selected={selected()}
                      data-testid={`command-item-${item.id}`}
                      onMouseEnter={() => setHighlight(index())}
                      onClick={() => {
                        props.onClose()
                        item.run()
                      }}
                      class={`flex h-9 w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 text-left transition-colors ${
                        selected() ? 'bg-press-raised' : 'hover:bg-hover-raised'
                      }`}
                    >
                      <span class="flex min-w-0 flex-1 items-center gap-2">
                        <span class="w-14 shrink-0 truncate text-[11px] text-muted">
                          {item.group}
                        </span>
                        <span
                          class={`min-w-0 flex-1 truncate text-[13px] text-title ${
                            item.active ? 'font-semibold' : ''
                          }`}
                        >
                          {item.label}
                        </span>
                      </span>
                      <Show
                        when={item.active}
                        fallback={
                          <Show when={item.hint}>
                            {(h) => <span class="shrink-0 text-[11px] text-muted">{h()}</span>}
                          </Show>
                        }
                      >
                        <Icon name="check" size={13} class="text-accent" />
                      </Show>
                    </button>
                  )
                }}
              </For>
            </div>
          </Show>
        </div>
      </div>
    </ModalDialog>
  )
}
