import { bi } from '../../theme/i18n.ts'
import { serverText } from '../../protocol/i18n/serverText.ts'
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  onMount,
  Show,
  untrack,
} from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import { buildChildSessionView } from '../../protocol/features/subagents/childView.ts'
import {
  splitSubagents,
  subagentDisplayState,
  subagentFailureText,
} from '../../protocol/features/subagents/subagents.ts'
import type { DurableEvent, SubagentItem, TeamBoard } from '../../protocol/types.ts'
import { Icon } from '../Icon.tsx'
import { MarkdownView } from '../MarkdownView.tsx'
import {
  Badge,
  type BadgeTone,
  Btn,
  EmptyNote,
  ErrorAlert,
  IconBtn,
  SegmentedControl,
  StatusDot,
  type StatusTone,
} from '../Primitives.tsx'
import { ThinkingFold } from '../ThinkingFold.tsx'
import { ChildLedgerView } from './ChildLedgerView.tsx'
import {
  buildSubagentDetailModel,
  formatSubagentModelDisplay,
  type SubagentDetailEntry,
  type SubagentRoundModel,
} from './subagentDetailModel.ts'
import { TeamUsageCard } from './TeamUsageCard.tsx'
import { formatDurationShort, formatErrorText, stateLabelZh, stateTone } from './types.ts'

export interface AgentsTabProps {
  readonly controller: MinarController
  readonly selectedSubagentId: string | null
  readonly onSelectSubagent: (childId: string | null) => void
  readonly refreshNonce?: number
}

type TeamCardItem = TeamBoard['cards'][number]
type SubagentDetailTab = 'log' | 'ledger'

const CARD_STATE_LABELS: Readonly<Record<TeamCardItem['card_state'], string>> = {
  running: bi("In progress", "进行中"),
  ready_to_verify: bi("Awaiting acceptance", "待验收"),
  needs_work: bi("Needs changes", "需修改"),
  waiting: bi("Awaiting reply", "等待回复"),
  accepted: bi("Accepted", "已验收"),
}

function cardStateTone(state: TeamCardItem['card_state']): BadgeTone {
  if (state === 'running') return 'running'
  if (state === 'accepted') return 'ok'
  if (state === 'needs_work') return 'bad'
  return 'attn'
}

function toolStateDotTone(state: string): StatusTone {
  if (state === 'running' || state === 'pending') return 'running'
  if (state === 'failed' || state === 'error' || state === 'denied') return 'bad'
  if (state === 'completed' || state === 'succeeded') return 'ok'
  return 'attn'
}

function avatarLetter(name: string): string {
  return (name.trim()[0] ?? 'A').toUpperCase()
}

function oneLineSnippet(raw: string | null | undefined): string {
  return raw ? raw.replace(/\s+/g, ' ').trim() : ''
}

function subagentDurationLabel(item: SubagentItem, now: number): string {
  if (item.state === 'running' && typeof item.started_at_ms === 'number') {
    return formatDurationShort(Math.max(Number(item.duration_ms ?? 0), now - item.started_at_ms))
  }
  return typeof item.duration_ms === 'number' ? formatDurationShort(item.duration_ms) : ''
}

/** Clamped task card matching official `ChildTaskText` so auto-injected handoff boilerplate stays tucked away. */
function SubagentTaskCard(props: {
  readonly text: string
  readonly compact?: boolean
}): JSX.Element {
  const [expanded, setExpanded] = createSignal(false)
  const [clipped, setClipped] = createSignal(false)
  let textEl: HTMLDivElement | undefined

  const measure = (): void => {
    const el = textEl
    if (!el || expanded()) return
    if (el.clientHeight > 0) {
      setClipped(el.scrollHeight > el.clientHeight + 1)
    } else {
      setClipped(props.text.length > 140 || props.text.split('\n').length > 3)
    }
  }

  onMount(() => {
    const el = textEl
    if (!el || typeof ResizeObserver === 'undefined') return
    const observer = new ResizeObserver(measure)
    observer.observe(el)
    onCleanup(() => observer.disconnect())
  })

  createEffect(() => {
    void props.text
    void expanded()
    queueMicrotask(measure)
  })

  return (
    <div
      data-testid="agent-task-card"
      class="flex flex-col gap-1.5 rounded-[9px] border border-line bg-paper px-3 py-2.5"
    >
      <span class="text-[11px] font-medium text-muted">{bi("Task", "任务")}</span>
      <div
        ref={textEl}
        class={`text-[12.5px] leading-[1.58] whitespace-pre-wrap text-title select-text ${
          !expanded() ? (props.compact ? 'line-clamp-2' : 'line-clamp-3') : ''
        }`}
      >
        {props.text}
      </div>
      <Show when={expanded() || clipped()}>
        <button
          type="button"
          data-testid="agent-task-toggle"
          aria-expanded={expanded()}
          onClick={() => setExpanded((v) => !v)}
          class="self-start cursor-pointer text-[11.5px] font-medium text-accent transition-opacity hover:opacity-80"
        >
          {expanded() ? bi("Collapse", "收起") : bi("Expand all", "展开全部")}
        </button>
      </Show>
    </div>
  )
}

function SubagentToolItem(props: {
  readonly entry: Extract<SubagentDetailEntry, { readonly kind: 'tool' }>
}): JSX.Element {
  const [open, setOpen] = createSignal(false)
  const hasDetails = (): boolean =>
    Boolean(props.entry.argsPreview || props.entry.outputPreview || props.entry.errorText)

  return (
    <div data-testid="agent-tool-row" class="flex flex-col rounded-[7px] bg-hover-paper/75">
      <button
        type="button"
        aria-expanded={open()}
        disabled={!hasDetails()}
        onClick={() => {
          if (hasDetails()) setOpen((v) => !v)
        }}
        class="flex min-h-[30px] w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1 text-left transition-colors hover:bg-hover-paper disabled:cursor-default"
      >
        <StatusDot tone={toolStateDotTone(props.entry.state)} size={6} />
        <span class="shrink-0 font-mono text-[12px] font-medium text-title">
          {props.entry.name}
        </span>
        <Show when={props.entry.summary}>
          <span class="min-w-0 flex-1 truncate text-[11.5px] text-muted">
            {props.entry.summary}
          </span>
        </Show>
        <Show when={!props.entry.summary}>
          <span class="flex-1" />
        </Show>
        <Show when={props.entry.durationMs !== undefined}>
          <span class="shrink-0 font-mono text-[11px] text-muted tabular-nums">
            {formatDurationShort(props.entry.durationMs ?? 0)}
          </span>
        </Show>
        <Show when={props.entry.state !== 'completed' && props.entry.state !== 'succeeded'}>
          <Badge label={stateLabelZh(props.entry.state)} tone={stateTone(props.entry.state)} />
        </Show>
        <Show when={hasDetails()}>
          <Icon
            name="chevron"
            size={12}
            class={`shrink-0 text-muted transition-transform duration-150 ${open() ? 'rotate-90' : ''}`}
          />
        </Show>
      </button>

      <Show when={open() && hasDetails()}>
        <div class="ui-disclosure-in flex flex-col gap-1.5 border-t border-line px-2.5 py-2">
          <Show when={props.entry.errorText}>
            <pre class="m-0 max-h-[160px] overflow-auto rounded-[6px] bg-bad-bg p-2 font-mono text-[11px] leading-[1.5] whitespace-pre-wrap break-words text-bad">
              {props.entry.errorText}
            </pre>
          </Show>
          <Show when={props.entry.argsPreview}>
            <pre class="m-0 max-h-[140px] overflow-auto rounded-[6px] bg-paper p-2 font-mono text-[11px] leading-[1.5] whitespace-pre-wrap break-words text-muted">
              {props.entry.argsPreview}
            </pre>
          </Show>
          <Show when={props.entry.outputPreview}>
            <pre class="m-0 max-h-[200px] overflow-auto rounded-[6px] bg-paper p-2 font-mono text-[11px] leading-[1.5] whitespace-pre-wrap break-words text-ink">
              {props.entry.outputPreview}
            </pre>
          </Show>
        </div>
      </Show>
    </div>
  )
}

function SubagentRoundFlow(props: {
  readonly round: SubagentRoundModel
  readonly childId: string
  readonly onLoadFullText?: (messageId: string) => Promise<void>
}): JSX.Element {
  const [loadingFull, setLoadingFull] = createSignal(false)

  const handleLoadFull = async (messageId: string): Promise<void> => {
    if (!props.onLoadFullText || loadingFull()) return
    setLoadingFull(true)
    try {
      await props.onLoadFullText(messageId)
    } finally {
      setLoadingFull(false)
    }
  }

  return (
    <div class="flex flex-col gap-2">
      <Show when={props.round.taskText}>
        <SubagentTaskCard
          text={props.round.taskText}
          compact={!props.round.isLive && props.round.roundNumber > 1}
        />
      </Show>

      <For each={props.round.entries}>
        {(entry) => {
          if (entry.kind === 'window') {
            return (
              <div class="my-1 flex items-center gap-2 text-[11px] text-muted select-none">
                <div class="h-px flex-1 bg-line" />
                <span>{entry.label}</span>
                <div class="h-px flex-1 bg-line" />
              </div>
            )
          }
          if (entry.kind === 'reasoning') {
            return (
              <ThinkingFold
                foldKey={`child:${props.childId}:${entry.key}`}
                text={entry.text}
                streaming={entry.streaming}
                testID="agent-thinking-fold"
              />
            )
          }
          if (entry.kind === 'tool') {
            return <SubagentToolItem entry={entry} />
          }
          if (entry.kind === 'error') {
            return <ErrorAlert message={entry.text} />
          }
          if (entry.kind === 'result') {
            return (
              <div
                data-testid="agent-result-card"
                class="flex flex-col gap-1 border-l-[2.5px] border-accent py-0.5 pl-3"
              >
                <span class="text-[11px] font-medium text-accent">{bi("Subagent conclusion", "子代理结论")}</span>
                <MarkdownView content={entry.text} class="text-[13px] leading-[1.62]" />
              </div>
            )
          }
          if (entry.kind === 'question') {
            return (
              <div class="flex flex-col gap-1 rounded-[8px] border border-attn-border bg-attn-bg px-3 py-2">
                <span class="text-[11px] font-medium text-attn-text">{bi("Subagent question", "子代理提问")}</span>
                <MarkdownView content={entry.text} class="text-[12.5px] leading-[1.58]" />
              </div>
            )
          }
          if (entry.kind === 'message') {
            return (
              <div class="rounded-[8px] border border-line bg-hover-paper/60 px-3 py-2">
                <div class="mb-1 text-[11px] font-medium text-muted">{bi("Main session message", "主会话消息")}</div>
                <MarkdownView content={entry.text} class="text-[12.5px] leading-[1.58]" />
              </div>
            )
          }
          return (
            <div class="px-0.5">
              <MarkdownView
                content={entry.text}
                streaming={props.round.isLive}
                class="text-[12.5px] leading-[1.6]"
              />
            </div>
          )
        }}
      </For>

      <Show when={props.round.deferredAssistantId}>
        {(msgId) => (
          <div class="flex items-center justify-between gap-2 rounded-[7px] border border-line bg-hover-paper px-2.5 py-1.5 text-[11.5px] text-muted">
            <span>{bi("Long content, preview truncated", "正文较长，已截断预览")}</span>
            <Btn
              label={loadingFull() ? bi("Loading…", "加载中…") : bi("Load full content", "加载完整正文")}
              size="sm"
              variant="default"
              disabled={loadingFull()}
              onPress={() => void handleLoadFull(msgId())}
            />
          </div>
        )}
      </Show>
    </div>
  )
}

function EarlierRoundFold(props: {
  readonly round: SubagentRoundModel
  readonly childId: string
  readonly onLoadFullText?: (messageId: string) => Promise<void>
}): JSX.Element {
  const [open, setOpen] = createSignal(false)
  const summaryText = (): string => {
    const state = props.round.hasQuestion ? bi("Awaiting reply", "等待回复") : stateLabelZh(props.round.status)
    return props.round.toolCount > 0 ? bi(`${state} / ${props.round.toolCount} tool calls`, `${state} ${props.round.toolCount} 次工具调用`) : state
  }

  return (
    <div class="flex flex-col rounded-[8px] border border-line bg-paper">
      <button
        type="button"
        aria-expanded={open()}
        onClick={() => setOpen((v) => !v)}
        class="flex min-h-[32px] w-full cursor-pointer items-center gap-2 rounded-[8px] px-2.5 py-1 text-left transition-colors hover:bg-hover-paper"
      >
        <StatusDot tone={toolStateDotTone(props.round.status)} size={6} />
        <span class="text-[12px] font-medium text-title">{bi(`Round ${props.round.roundNumber}`, `第 ${props.round.roundNumber} 轮`)}</span>
        <span class="min-w-0 flex-1 truncate text-[11.5px] text-muted">{summaryText()}</span>
        <Icon
          name="chevron"
          size={12}
          class={`shrink-0 text-muted transition-transform duration-150 ${open() ? 'rotate-90' : ''}`}
        />
      </button>
      <Show when={open()}>
        <div class="ui-disclosure-in border-t border-line p-2.5">
          <SubagentRoundFlow
            round={props.round}
            childId={props.childId}
            onLoadFullText={props.onLoadFullText}
          />
        </div>
      </Show>
    </div>
  )
}

export function AgentsTab(props: AgentsTabProps): JSX.Element {
  const [listLoading, setListLoading] = createSignal(false)
  const [listError, setListError] = createSignal<string | null>(null)
  const [nowMs, setNowMs] = createSignal(Date.now())
  const [endedExpanded, setEndedExpanded] = createSignal(true)
  const [detailTab, setDetailTab] = createSignal<SubagentDetailTab>('log')
  const [reportExpanded, setReportExpanded] = createSignal(false)
  const [detailEvents, setDetailEvents] = createSignal<readonly DurableEvent[]>([])
  const [detailLoading, setDetailLoading] = createSignal(false)
  const [detailError, setDetailError] = createSignal<string | null>(null)
  const [stoppingId, setStoppingId] = createSignal<string | null>(null)

  let listGen = 0
  let detailGen = 0

  const activeSessionId = () => props.controller.store.activeSessionId()
  const isConnected = () => props.controller.store.connection().status === 'connected'

  const items = createMemo<readonly SubagentItem[]>(() => {
    const sid = activeSessionId()
    return sid ? (props.controller.subagentsBySession()[sid] ?? []) : []
  })
  const teamBoard = createMemo<TeamBoard | undefined>(() => {
    const sid = activeSessionId()
    return sid ? props.controller.teamBoardsBySession()[sid] : undefined
  })
  const grouped = createMemo(() => splitSubagents(items()))
  const selectedItem = createMemo(() =>
    props.selectedSubagentId
      ? items().find((i) => i.child_id === props.selectedSubagentId)
      : undefined,
  )

  const refreshList = async (sid?: string): Promise<void> => {
    const targetSid = sid ?? activeSessionId()
    if (!targetSid) return
    const ticket = ++listGen
    setListLoading(true)
    setListError(null)
    try {
      await props.controller.loadSubagents(targetSid, true)
    } catch (err) {
      if (ticket === listGen) setListError(formatErrorText(err))
    } finally {
      if (ticket === listGen) setListLoading(false)
    }
  }

  const refreshDetail = async (childId: string): Promise<void> => {
    const ticket = ++detailGen
    setDetailLoading(true)
    setDetailError(null)
    try {
      const events = await props.controller.loadChildSessionEvents(childId)
      if (ticket === detailGen) setDetailEvents(events)
    } catch (err) {
      if (ticket === detailGen) setDetailError(formatErrorText(err))
    } finally {
      if (ticket === detailGen) setDetailLoading(false)
    }
  }

  createEffect(() => {
    const sid = activeSessionId()
    if (sid && isConnected()) void refreshList(sid)
  })

  let lastRefreshNonce = untrack(() => props.refreshNonce ?? 0)
  createEffect(() => {
    const nonce = props.refreshNonce ?? 0
    if (nonce <= lastRefreshNonce) return
    lastRefreshNonce = nonce
    if (!isConnected()) return
    if (props.selectedSubagentId) void refreshDetail(props.selectedSubagentId)
    else void refreshList()
  })

  createEffect(() => {
    if (grouped().running.length === 0) return
    const timer = setInterval(() => setNowMs(Date.now()), 1000)
    onCleanup(() => clearInterval(timer))
  })

  createEffect(() => {
    const childId = props.selectedSubagentId
    setDetailTab('log')
    setReportExpanded(false)
    if (!childId) {
      setDetailEvents([])
      setDetailError(null)
      setDetailLoading(false)
      return
    }
    if (isConnected()) void refreshDetail(childId)
  })

  const childView = createMemo(() => buildChildSessionView(detailEvents()))
  const detailStatus = createMemo(() => {
    const item = selectedItem()
    if (item) return subagentDisplayState(item)
    const v = childView()
    if (!v.finished) return 'running'
    return v.terminalStatus === 'succeeded' ? 'completed' : (v.terminalStatus ?? 'failed')
  })

  const detailModel = createMemo(() =>
    buildSubagentDetailModel(childView(), selectedItem(), detailStatus() === 'running'),
  )

  const detailDuration = createMemo(() => {
    const item = selectedItem()
    return item ? subagentDurationLabel(item, nowMs()) : ''
  })

  const detailFailure = createMemo(() => {
    const status = detailStatus()
    if (status !== 'failed' && status !== 'interrupted' && status !== 'paused') return undefined
    return subagentFailureText(selectedItem())
  })

  const detailReport = createMemo(() => childView().latestReport ?? selectedItem()?.latest_report)

  const detailTabOptions = createMemo(() => [
    { id: 'log' as const, name: bi("Conversation", "对话") },
    { id: 'ledger' as const, name: bi(`Work notes ${detailModel().notes.length}`, `工作备忘 ${detailModel().notes.length}`) },
  ])

  const canStopSubagent = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['session.subagent_stop'],
  )

  const handleStopSelected = async (): Promise<void> => {
    const sid = activeSessionId()
    const cid = props.selectedSubagentId
    if (!sid || !cid || stoppingId() !== null) return
    setStoppingId(cid)
    setDetailError(null)
    try {
      await props.controller.stopSubagent(sid, cid)
      await refreshDetail(cid)
    } catch (err) {
      setDetailError(formatErrorText(err))
    } finally {
      if (stoppingId() === cid) setStoppingId(null)
    }
  }

  const handleLoadChildFullText = async (messageId: string): Promise<void> => {
    const cid = props.selectedSubagentId
    if (!cid) return
    await props.controller.loadDeferredMessageContent(cid, messageId, 'text')
    await refreshDetail(cid)
  }

  const renderRow = (item: SubagentItem, divider: boolean): JSX.Element => {
    const name = item.name || item.child_id.slice(0, 12) || bi("Subagents", "子代理")
    const displayState = subagentDisplayState(item)
    const duration = subagentDurationLabel(item, nowMs())
    const model = formatSubagentModelDisplay(undefined, item)
    const snippet =
      oneLineSnippet(item.latest_report?.text) ||
      oneLineSnippet(item.task_summary) ||
      oneLineSnippet(item.brief)
    const failure = item.state !== 'running' ? subagentFailureText(item) : undefined

    return (
      <button
        type="button"
        data-testid={`subagent-row-${item.child_id}`}
        disabled={!item.child_id}
        onClick={() => {
          if (item.child_id) props.onSelectSubagent(item.child_id)
        }}
        class={`flex w-full cursor-pointer items-start gap-2.5 rounded-[6px] px-1.5 py-2.5 text-left transition-colors hover:bg-hover-paper active:bg-press-paper ${
          divider ? 'border-t border-line' : ''
        }`}
      >
        <span class="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-picked text-[11px] font-semibold text-title">
          {avatarLetter(name)}
        </span>
        <div class="flex min-w-0 flex-1 flex-col gap-1">
          <div class="flex items-center gap-1.5">
            <span class="min-w-0 flex-1 truncate text-[13px] font-medium text-title">{name}</span>
            <Badge label={stateLabelZh(displayState)} tone={stateTone(displayState)} />
            <Show when={duration}>
              <span class="shrink-0 font-mono text-[11px] text-muted tabular-nums">{duration}</span>
            </Show>
          </div>
          <Show when={model || item.readonly}>
            <div class="flex flex-wrap items-center gap-1.5">
              <Show when={item.readonly}>
                <Badge label={bi("Read-only", "只读")} tone="neutral" />
              </Show>
              <Show when={model}>
                <span class="truncate font-mono text-[11px] text-muted">{model}</span>
              </Show>
            </div>
          </Show>
          <Show when={snippet}>
            <div class="line-clamp-2 text-[12px] leading-[17px] text-ink">{snippet}</div>
          </Show>
          <Show when={failure}>
            {(f) => <div class="line-clamp-2 text-[11px] text-bad">{serverText(f())}</div>}
          </Show>
        </div>
      </button>
    )
  }

  const teamCards = createMemo(() => teamBoard()?.cards ?? [])

  return (
    <Show
      when={props.selectedSubagentId !== null}
      fallback={
        <div class="flex h-full flex-col gap-3.5 overflow-y-auto px-3.5 pt-3 pb-5">
          <ErrorAlert message={listError()} />

          <Show when={teamCards().length > 0}>
            <div class="flex flex-col gap-1.5">
              <span class="text-[11px] font-medium text-muted">{bi(`Team board ${teamCards().length}`, `团队看板 ${teamCards().length}`)}</span>
              <div class="border-t border-line">
                <For each={teamCards()}>
                  {(card, idx) => (
                    <button
                      type="button"
                      data-testid={`team-card-${card.child}`}
                      onClick={() => {
                        if (card.child) props.onSelectSubagent(card.child)
                      }}
                      class={`flex w-full cursor-pointer flex-col gap-1.5 rounded-[6px] px-1.5 py-2.5 text-left hover:bg-hover-paper ${
                        idx() > 0 ? 'border-t border-line' : ''
                      }`}
                    >
                      <div class="line-clamp-2 text-[13px] font-medium text-title">{card.task}</div>
                      <div class="flex items-center justify-between gap-2">
                        <span class="truncate font-mono text-[11px] text-muted">
                          {card.label || card.child}
                        </span>
                        <div class="flex shrink-0 items-center gap-1">
                          <Show when={card.artifacts.length > 0}>
                            <Badge label={bi(`${card.artifacts.length} artifacts`, `${card.artifacts.length} 产物`)} />
                          </Show>
                          <Badge
                            label={CARD_STATE_LABELS[card.card_state]}
                            tone={cardStateTone(card.card_state)}
                          />
                        </div>
                      </div>
                      <div class="flex flex-wrap items-center gap-1 text-[11px] text-muted">
                        <span>{bi(`Owner: ${card.owner === activeSessionId() ? bi("Main session","主会话") : card.owner}`, `负责人：${card.owner === activeSessionId() ? bi("Main session","主会话") : card.owner}`)}</span>
                        <Badge
                          label={bi(`Task: ${stateLabelZh(card.job_state)}`, `任务：${stateLabelZh(card.job_state)}`)}
                          tone={stateTone(card.job_state)}
                        />
                        <Badge
                          label={bi(`Process: ${card.resident_phase ? { running: bi("Running","运行中"), standby: bi("Standby","待命"), quota_paused: bi("Quota paused","额度暂停"), released: bi("Released","已释放") }[card.resident_phase] : bi("None","无")}`, `进程：${card.resident_phase ? { running: bi("Running","运行中"), standby: bi("Standby","待命"), quota_paused: bi("Quota paused","额度暂停"), released: bi("Released","已释放") }[card.resident_phase] : bi("None","无")}`)}
                        />
                      </div>
                      <div class="whitespace-pre-wrap text-[11px] text-ink">
                        <span class="text-muted">{bi("Acceptance: ", "验收：")}</span>
                        {card.acceptance.kind === 'named_test'
                          ? `${card.acceptance.command}（${card.acceptance.cwd}）`
                          : card.acceptance.criterion || bi("Owner review", "负责人审核")}
                      </div>
                      <Show when={card.artifacts.length}>
                        <div class="flex flex-col gap-0.5 text-[11px] text-muted">
                          <span>{bi("Artifacts", "产物")}</span>
                          <For each={card.artifacts}>
                            {(artifact) => (
                              <span class="font-mono break-all text-ink">{artifact}</span>
                            )}
                          </For>
                        </div>
                      </Show>
                      <Show when={card.open_questions.length}>
                        <div class="flex flex-col gap-0.5 text-[11px] text-muted">
                          <span>{bi("Open questions", "待处理问题")}</span>
                          <For each={card.open_questions}>
                            {(question) => (
                              <span class="whitespace-pre-wrap text-ink">
                                {question.text}
                                {bi(`(Asked by: ${question.asker} / Decision: ${question.owner})`, `（提问：${question.asker} / 决策：${question.owner}）`)}
                              </span>
                            )}
                          </For>
                        </div>
                      </Show>
                    </button>
                  )}
                </For>
              </div>
            </div>
          </Show>

          <Show when={teamBoard()?.usage}>{(usage) => <TeamUsageCard usage={usage()} />}</Show>

          <Show when={grouped().running.length > 0}>
            <div class="flex flex-col gap-1.5">
              <span class="text-[11px] font-medium text-muted">
                {bi(`Running ${grouped().running.length}`, `运行中 ${grouped().running.length}`)}
              </span>
              <div class="border-t border-line">
                <For each={grouped().running}>{(item, idx) => renderRow(item, idx() > 0)}</For>
              </div>
            </div>
          </Show>

          <Show when={grouped().finished.length > 0}>
            <div class="flex flex-col gap-1.5">
              <button
                type="button"
                onClick={() => setEndedExpanded((v) => !v)}
                class="flex cursor-pointer items-center gap-1 rounded-[6px] px-1 py-0.5 text-[11px] font-medium text-muted hover:bg-hover-paper"
              >
                <Icon name={endedExpanded() ? 'down' : 'chevron'} size={12} />
                <span>{bi(`Finished ${grouped().finished.length}`, `已结束 ${grouped().finished.length}`)}</span>
              </button>
              <Show when={endedExpanded()}>
                <div class="border-t border-line">
                  <For each={grouped().finished}>{(item, idx) => renderRow(item, idx() > 0)}</For>
                </div>
              </Show>
            </div>
          </Show>

          <Show
            when={
              items().length === 0 && teamCards().length === 0 && !listLoading() && !listError()
            }
          >
            <EmptyNote label={bi("No subagents", "暂无子代理")} testID="agents-empty" />
          </Show>
        </div>
      }
    >
      <div class="flex h-full flex-col">
        {/* Structured Subagent Header (aligned with official SubagentHead + SubagentDetail tabs) */}
        <div
          data-testid="agent-detail-head"
          class="flex shrink-0 flex-col gap-2 border-b border-line px-3 py-2.5"
        >
          <div class="flex items-center gap-1.5">
            <Btn
              iconName="back"
              label={bi("All subagents", "全部子代理")}
              size="sm"
              variant="ghost"
              surface="paper"
              testID="agent-detail-back"
              onPress={() => props.onSelectSubagent(null)}
            />
            <span class="min-w-0 flex-1 truncate text-[13px] font-semibold text-title">
              {selectedItem()?.name || (props.selectedSubagentId ?? '').slice(0, 12)}
            </span>
            <IconBtn
              iconName="refresh"
              size="sm"
              surface="paper"
              tooltip={detailLoading() ? bi("Refreshing…", "刷新中…") : bi("Refresh details", "刷新详情")}
              accessibilityLabel={bi("Refresh subagent details", "刷新子代理详情")}
              disabled={detailLoading() || !isConnected()}
              testID="agent-detail-refresh"
              onPress={() => {
                if (props.selectedSubagentId) void refreshDetail(props.selectedSubagentId)
              }}
            />
            <Show
              when={detailStatus() === 'running' && Boolean(activeSessionId()) && canStopSubagent()}
            >
              <Btn
                iconName="stop"
                label={stoppingId() === props.selectedSubagentId ? bi("Stopping…", "停止中…") : bi("Stop", "停止")}
                size="sm"
                variant="bad"
                disabled={stoppingId() !== null || !isConnected()}
                testID="agent-detail-stop"
                onPress={() => void handleStopSelected()}
              />
            </Show>
          </div>

          {/* Facts strip: state, duration, tier/model, readonly/trigger tags */}
          <div class="flex flex-wrap items-center gap-1.5 text-[11.5px]">
            <Badge label={stateLabelZh(detailStatus())} tone={stateTone(detailStatus())} />
            <Show when={detailDuration()}>
              <span class="font-mono text-muted tabular-nums">{detailDuration()}</span>
            </Show>
            <Show when={detailModel().modelDisplay}>
              <span
                title={detailModel().modelDisplay}
                class="min-w-0 truncate font-mono text-[11px] text-muted"
              >
                {detailModel().modelDisplay}
              </span>
            </Show>
            <Show when={selectedItem()?.readonly}>
              <Badge label={bi("Read-only", "只读")} tone="neutral" />
            </Show>
            <Show when={detailModel().triggerLabel}>
              {(tag) => <Badge label={tag()} tone="neutral" />}
            </Show>
          </div>

          <Show when={selectedItem()?.task_summary}>
            {(summary) => (
              <div class="line-clamp-2 text-[12.5px] leading-[1.48] text-title">{summary()}</div>
            )}
          </Show>

          <Show when={detailFailure()}>
            {(reason) => (
              <div class="rounded-[7px] bg-bad-bg px-2.5 py-1.5 text-[11.5px] leading-[1.45] text-bad">
                {bi(`Failure reason: ${serverText(reason())}`, `失败原因：${serverText(reason())}`)}
              </div>
            )}
          </Show>

          <Show when={detailStatus() === 'pending_delivery'}>
            <div class="rounded-[7px] bg-attn-bg px-2.5 py-1.5 text-[11.5px] text-attn-text">
              {bi("Subagent results will be delivered automatically after the main session finishes its turn", "主会话本轮结束后自动交付子代理结果")}</div>
          </Show>

          <Show when={detailStatus() === 'running' && detailReport()}>
            {(rep) => (
              <button
                type="button"
                aria-expanded={reportExpanded()}
                onClick={() => setReportExpanded((v) => !v)}
                class="flex w-full cursor-pointer items-start gap-1.5 rounded-[7px] bg-hover-paper px-2.5 py-1.5 text-left text-[11.5px] text-ink transition-colors hover:bg-press-paper"
              >
                <StatusDot tone="running" size={6} />
                <span class={reportExpanded() ? 'whitespace-pre-wrap' : 'line-clamp-1'}>
                  {oneLineSnippet(rep().text)}
                </span>
              </button>
            )}
          </Show>

          {/* Conversation / Ledger sub-tabs */}
          <div data-testid="agent-detail-tabs" class="pt-0.5">
            <SegmentedControl
              options={detailTabOptions()}
              value={detailTab()}
              size="sm"
              onChange={setDetailTab}
              testIDPrefix="agent-detail-tab"
              accessibilityLabel={bi("Subagent detail view", "子代理详情视图")}
            />
          </div>
        </div>

        {/* Scrollable detail body */}
        <div class="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto px-3 py-3">
          <ErrorAlert message={detailError()} />
          <Show when={detailLoading() && detailEvents().length === 0}>
            <EmptyNote label={bi("Loading subagent history…", "正在加载子代理记录…")} />
          </Show>

          <Show when={detailTab() === 'log'}>
            <div data-testid="agent-log-panel" class="flex flex-col gap-2.5">
              <For each={detailModel().earlierRounds}>
                {(round) => (
                  <EarlierRoundFold
                    round={round}
                    childId={props.selectedSubagentId ?? ''}
                    onLoadFullText={handleLoadChildFullText}
                  />
                )}
              </For>

              <SubagentRoundFlow
                round={detailModel().currentRound}
                childId={props.selectedSubagentId ?? ''}
                onLoadFullText={handleLoadChildFullText}
              />

              <Show
                when={
                  !detailLoading() &&
                  detailModel().earlierRounds.length === 0 &&
                  !detailModel().currentRound.taskText &&
                  detailModel().currentRound.entries.length === 0
                }
              >
                <EmptyNote label={bi("No execution records", "暂无执行记录")} />
              </Show>
            </div>
          </Show>

          <Show when={detailTab() === 'ledger'}>
            <ChildLedgerView
              notes={[...childView().earlier.flatMap((round) => round.notes), ...childView().notes]}
            />
          </Show>
        </div>
      </div>
    </Show>
  )
}
