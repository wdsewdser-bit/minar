import { type Accessor, createMemo, createSignal, For, type JSX, onCleanup, Show } from 'solid-js'
import { showTimePref } from '../../../web/src/lib/prefs.ts'
import { formatExactTime, formatTime } from '../../../web/src/lib/format/time.ts'
import type { MinarStore } from '../kernel/store.ts'
import {
  sliceLiveTail,
  type TimelineAssistantRow,
  type TimelineGroupSegment,
  type TimelineLiveRow,
  type TimelineNotificationRow,
  type TimelineReasoningSegment,
  type TimelineRow,
  type TimelineTurnRow,
  type TimelineTurnSegment,
  type TimelineUserRow,
  type ToolViewModel,
} from '../kernel/timelineModel.ts'
import { shortModelLabel } from '../protocol/features/models/modelLabels.ts'
import { prefetchSummary } from '../protocol/features/timeline/prefetch.ts'
import type { StateMark } from '../protocol/lib/labels.ts'
import type { TurnUsageSummary } from '../protocol/types.ts'
import { COPY, TELEMETRY_COPY } from '../theme/copy.ts'
import { Icon, type IconName } from './Icon.tsx'
import { MarkdownView } from './MarkdownView.tsx'
import {
  Badge,
  HoverMetricRow,
  IconBtn,
  InfoHoverCard,
  StatusDot,
  type StatusTone,
} from './Primitives.tsx'
import { ThinkingFold } from './ThinkingFold.tsx'

export interface TimelineRevertTarget {
  readonly sessionId: string
  readonly messageId: string
  readonly turn: number
  readonly text: string
}

export interface TimelineRowViewProps {
  readonly row: TimelineRow
  readonly sessionId: string
  readonly store: MinarStore
  readonly isSessionRunning: Accessor<boolean>
  readonly isMessagePinned: (messageId: string) => boolean
  readonly onLoadDeferredTool: (seq: string) => void
  readonly onLoadDeferredMessage: (messageId: string, field: 'text' | 'reasoning') => void
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onRevertMessage?: (target: TimelineRevertTarget) => void
  readonly onCancelQueuedInput: (inputId: string) => void
  readonly onSkipPrefetch: (callId: string) => void
  readonly onOpenSubagent?: (childId: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
  readonly onContinueTurn: () => void
}

function MessageTime(props: { readonly at?: number }): JSX.Element {
  return <Show when={showTimePref() && props.at && Number.isFinite(props.at)}>
    <time class="text-[11px] text-muted tabular-nums" dateTime={new Date(props.at!).toISOString()}
      title={formatExactTime(props.at!)}>{formatTime(props.at!)}</time>
  </Show>
}

function formatMs(ms: number | undefined): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return ''
  if (ms < 1000) return `${Math.round(ms)}ms`
  const sec = ms / 1000
  return sec < 10 ? `${sec.toFixed(1)}s` : `${Math.round(sec)}s`
}

function formatCompactCount(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1)}k`
  return String(Math.round(n))
}

function TurnUsageChip(props: {
  readonly usage: TurnUsageSummary
  readonly onClick: () => void
}): JSX.Element {
  const hitPercent = (): number =>
    Math.round(Math.max(0, Math.min(1, props.usage.cache_hit_rate)) * 100)
  const hasCacheHit = (): boolean => props.usage.cache_read_tokens > 0 || hitPercent() > 0
  const cacheWrite = (): number =>
    typeof props.usage.cache_write_tokens === 'number' && props.usage.cache_write_tokens > 0
      ? props.usage.cache_write_tokens
      : 0

  return (
    <InfoHoverCard
      width={228}
      placement="top-end"
      trigger={
        <button
          type="button"
          onClick={props.onClick}
          class="inline-flex h-5 cursor-pointer items-center gap-1.5 rounded-[5px] px-1 text-[11.5px] leading-none text-muted tabular-nums transition-colors hover:bg-hover-paper hover:text-title"
        >
          <span class="leading-none">{`↑${formatCompactCount(props.usage.input_tokens)}`}</span>
          <span class="leading-none">{`↓${formatCompactCount(props.usage.output_tokens)}`}</span>
          <Show when={hasCacheHit()}>
            <span class="inline-flex items-center gap-0.5 leading-none font-medium text-hud-cache">
              <Icon name="database" size={11} class="shrink-0" />
              <span class="leading-none">{`${hitPercent()}%`}</span>
            </span>
          </Show>
        </button>
      }
    >
      <div class="font-medium text-title">{TELEMETRY_COPY.turnUsageTitle}</div>
      <div class="flex flex-col gap-1">
        <HoverMetricRow
          label={TELEMETRY_COPY.inputTokens}
          value={props.usage.input_tokens.toLocaleString()}
        />
        <HoverMetricRow
          label={TELEMETRY_COPY.outputTokens}
          value={props.usage.output_tokens.toLocaleString()}
        />
        <Show when={props.usage.cache_read_tokens > 0}>
          <HoverMetricRow
            label={TELEMETRY_COPY.cacheReadTokens}
            value={props.usage.cache_read_tokens.toLocaleString()}
            valueClass="text-hud-cache"
          />
        </Show>
        <Show when={cacheWrite() > 0}>
          <HoverMetricRow
            label={TELEMETRY_COPY.cacheWriteTokens}
            value={cacheWrite().toLocaleString()}
          />
        </Show>
        <Show when={hasCacheHit()}>
          <HoverMetricRow
            label={TELEMETRY_COPY.cacheHitRate}
            value={`${hitPercent()}%`}
            valueClass="text-hud-cache"
          />
        </Show>
      </div>
      <div class="border-t border-line pt-1.5 text-[11px] text-muted">
        {TELEMETRY_COPY.clickForReceipt}
      </div>
    </InfoHoverCard>
  )
}

function markToTone(mark: StateMark): StatusTone {
  switch (mark) {
    case 'done':
      return 'ok'
    case 'running':
      return 'running'
    case 'failed':
      return 'bad'
    default:
      return 'attn'
  }
}

interface FlatActionDef {
  readonly id: string
  readonly iconName: IconName
  readonly label: string
  readonly active?: boolean
  readonly testID?: string
  readonly onPress: () => void
}

function FlatActionRow(props: {
  readonly actions: readonly FlatActionDef[]
  readonly align?: 'left' | 'right'
  readonly alwaysVisible?: boolean
}): JSX.Element {
  return (
    <div
      class={`flex items-center gap-0.5 transition-opacity duration-100 ${
        props.align === 'right' ? 'justify-end' : 'justify-start'
      } ${props.alwaysVisible ? 'opacity-100' : 'opacity-0 group-hover/msg:opacity-100 focus-within:opacity-100'}`}
    >
      <For each={props.actions}>
        {(act) => (
          <IconBtn
            iconName={act.iconName}
            iconSize={13}
            size="sm"
            surface="paper"
            active={act.active}
            tooltip={act.label}
            testID={act.testID}
            accessibilityLabel={act.label}
            onPress={act.onPress}
          />
        )}
      </For>
    </div>
  )
}

function useCopyFlag(): readonly [Accessor<boolean>, (text: string) => void] {
  const [copied, setCopied] = createSignal(false)
  let timer: ReturnType<typeof setTimeout> | undefined
  onCleanup(() => {
    if (timer !== undefined) clearTimeout(timer)
  })
  const copy = (text: string): void => {
    if (!text) return
    void navigator.clipboard?.writeText(text).catch(() => undefined)
    setCopied(true)
    if (timer !== undefined) clearTimeout(timer)
    timer = setTimeout(() => setCopied(false), 1600)
  }
  return [copied, copy]
}

// ── Flat Borderless Tool Row ─────────────────────────────────────────────────

function ToolRowView(props: {
  readonly tool: ToolViewModel
  readonly foldKey: string
  readonly store: MinarStore
  readonly onLoadDeferredTool: (seq: string) => void
  readonly onSkipPrefetch: (callId: string) => void
  readonly onOpenSubagent?: (childId: string) => void
}): JSX.Element {
  const open = (): boolean => props.store.isFoldOpen(props.foldKey)
  const t = () => props.tool
  const subagentChildId = (): string | null => {
    const raw = t().raw as Record<string, unknown>
    const cid = raw.child_session_id ?? raw.child_id ?? raw.subagent_id
    return typeof cid === 'string' && cid.trim() ? cid.trim() : null
  }
  const isPrefetch = (): boolean => t().name === 'prefetch'
  const summaryText = (): string => {
    if (isPrefetch()) {
      const pf = prefetchSummary(t().raw)
      if (pf) return pf
    }
    return t().rationale || t().runCodeHint || ''
  }

  return (
    <div data-testid={`tool-row-${t().callId}`} class="flex flex-col">
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          aria-expanded={open()}
          onClick={() => {
            const next = props.store.toggleFold(props.foldKey)
            const replay = t().replayContent
            if (next && replay && !t().formattedOutput && !t().errorText) {
              props.onLoadDeferredTool(replay.seq)
            }
          }}
          class="group/tool flex min-h-[26px] min-w-0 flex-1 cursor-pointer items-center gap-2 rounded-[6px] px-1.5 py-0.5 text-left transition-colors hover:bg-hover-paper"
        >
          <StatusDot tone={markToTone(t().mark)} size={6} />
          <span class="shrink-0 text-[12px] font-medium text-ink group-hover/tool:text-title">
            {t().displayName}
          </span>
          <Show when={summaryText()}>
            {(s) => (
              <span class="min-w-0 flex-1 truncate font-mono text-[11px] text-muted">{s()}</span>
            )}
          </Show>
          <Show when={t().inBackground}>
            <Badge label="后台" tone="running" />
          </Show>
          <Show when={t().failed}>
            <Badge label={t().stateLabel} tone="bad" />
          </Show>
          <Show when={t().durationMs !== undefined}>
            <span class="shrink-0 font-mono text-[11px] text-muted tabular-nums">
              {formatMs(t().durationMs)}
            </span>
          </Show>
          <Icon
            name="chevron"
            size={12}
            class={`text-muted transition-transform duration-150 ${open() ? 'rotate-90' : ''}`}
          />
        </button>

        <Show when={subagentChildId() && props.onOpenSubagent}>
          <button
            type="button"
            onClick={() => {
              const cid = subagentChildId()
              if (cid) props.onOpenSubagent?.(cid)
            }}
            class="shrink-0 cursor-pointer rounded-[5px] px-1.5 py-0.5 text-[11px] font-medium text-accent hover:bg-hover-paper"
          >
            查看子代理
          </button>
        </Show>

        <Show when={isPrefetch() && t().running}>
          <button
            type="button"
            onClick={() => props.onSkipPrefetch(t().callId)}
            class="shrink-0 cursor-pointer rounded-[5px] px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover-paper hover:text-title"
          >
            跳过
          </button>
        </Show>
      </div>

      <Show when={open()}>
        <div class="ui-disclosure-in mt-1 mb-1.5 ml-3 flex flex-col gap-1.5 border-l-2 border-line pl-3">
          <Show when={t().errorText}>
            {(err) => (
              <pre class="m-0 max-h-[240px] overflow-auto rounded-[6px] bg-bad-bg p-2 font-mono text-[11.5px] leading-[1.55] whitespace-pre-wrap break-words text-bad">
                {err()}
              </pre>
            )}
          </Show>
          <Show when={t().formattedOutput}>
            {(out) => (
              <pre class="m-0 max-h-[320px] overflow-auto rounded-[6px] bg-hover-paper p-2.5 font-mono text-[11.5px] leading-[1.55] whitespace-pre-wrap break-words text-ink">
                {out()}
              </pre>
            )}
          </Show>
          <Show when={!t().formattedOutput && !t().errorText}>
            <div class="text-[11.5px] text-muted">{t().running ? '正在执行…' : '无输出内容'}</div>
          </Show>
        </div>
      </Show>
    </div>
  )
}

// ── Reasoning Fold ───────────────────────────────────────────────────────────

function ReasoningSegmentView(props: {
  readonly seg: TimelineReasoningSegment
  readonly store: MinarStore
  readonly liveDelta?: string
}): JSX.Element {
  const fullText = (): string =>
    props.liveDelta ? `${props.seg.text}${props.liveDelta}` : props.seg.text
  const isStreaming = (): boolean => Boolean(props.seg.streaming || props.liveDelta)
  return (
    <ThinkingFold
      foldKey={props.seg.foldKey}
      store={props.store}
      text={fullText()}
      streaming={isStreaming()}
    />
  )
}

// ── Tool Group Fold ──────────────────────────────────────────────────────────

function ToolGroupSegmentView(props: {
  readonly seg: TimelineGroupSegment
  readonly store: MinarStore
  readonly onLoadDeferredTool: (seq: string) => void
  readonly onSkipPrefetch: (callId: string) => void
  readonly onOpenSubagent?: (childId: string) => void
}): JSX.Element {
  const open = (): boolean => props.store.isFoldOpen(props.seg.foldKey)
  const label = (): string => {
    const s = props.seg
    if (s.runningCount > 0) return `正在执行 ${s.totalCount} 项操作`
    if (s.failedCount > 0) return `已执行 ${s.totalCount} 项操作（${s.failedCount} 项失败）`
    return `已执行 ${s.totalCount} 项操作`
  }

  return (
    <div class="flex flex-col">
      <button
        type="button"
        aria-expanded={open()}
        onClick={() => props.store.toggleFold(props.seg.foldKey)}
        class="flex min-h-[26px] w-full cursor-pointer items-center gap-2 rounded-[6px] px-1.5 py-0.5 text-left transition-colors hover:bg-hover-paper"
      >
        <Icon name={open() ? 'down' : 'chevron'} size={12} class="text-muted" />
        <span class="text-[12px] font-medium text-muted">{label()}</span>
        <span class="flex items-center gap-1">
          <For each={props.seg.timeline.marks.slice(0, 8)}>
            {(m) => <StatusDot tone={markToTone(m)} size={5} />}
          </For>
        </span>
        <Show when={props.seg.timeline.totalMs > 0}>
          <span class="font-mono text-[11px] text-muted tabular-nums">
            {formatMs(props.seg.timeline.totalMs)}
          </span>
        </Show>
      </button>

      <Show when={open()}>
        <div class="mt-1 mb-1 ml-2.5 flex flex-col gap-0.5 border-l border-line pl-2.5">
          <For each={props.seg.items}>
            {(child) =>
              child.kind === 'reasoning' ? (
                <ReasoningSegmentView seg={child} store={props.store} />
              ) : (
                <ToolRowView
                  tool={child.tool}
                  foldKey={child.foldKey}
                  store={props.store}
                  onLoadDeferredTool={props.onLoadDeferredTool}
                  onSkipPrefetch={props.onSkipPrefetch}
                  onOpenSubagent={props.onOpenSubagent}
                />
              )
            }
          </For>
        </div>
      </Show>
    </div>
  )
}

// ── User Row ─────────────────────────────────────────────────────────────────

function UserRowView(props: {
  readonly row: TimelineUserRow
  readonly sessionId: string
  readonly pinned: boolean
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onRevertMessage?: (target: TimelineRevertTarget) => void
  readonly onCancelQueuedInput: (inputId: string) => void
}): JSX.Element {
  const [copied, copy] = useCopyFlag()
  const msg = () => props.row.message

  const actions = createMemo<readonly FlatActionDef[]>(() => {
    const list: FlatActionDef[] = [
      {
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? '已复制' : '复制',
        onPress: () => copy(msg().text),
      },
      {
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? '取消置顶' : '置顶',
        active: props.pinned,
        onPress: () => props.onTogglePin(msg().message_id, !props.pinned),
      },
    ]
    const msgSeq = msg().seq
    if (msgSeq) {
      list.push({
        id: 'fork',
        iconName: 'fork',
        label: COPY.branchChat,
        onPress: () => props.onForkMessage(msgSeq),
      })
    }
    if (props.onRevertMessage) {
      const onRevert = props.onRevertMessage
      list.push({
        id: 'revert',
        iconName: 'undo',
        label: '回滚至此',
        onPress: () =>
          onRevert({
            sessionId: props.sessionId,
            messageId: msg().message_id,
            turn: props.row.turnNumber,
            text: msg().text,
          }),
      })
    }
    return list
  })

  return (
    <div
      data-testid={`user-row-${msg().message_id}`}
      class="group/msg mx-auto flex w-full max-w-[740px] flex-col items-end gap-0.5 px-5 pt-2.5 pb-0.5"
    >
      <div class="max-w-[84%] rounded-[var(--ui-radius-bubble)] bg-bubble px-4 py-2.5 text-[14.5px] leading-[1.6] whitespace-pre-wrap break-words text-title">
        <Show when={(msg().attachments?.length ?? 0) > 0}>
          <div class="mb-2 flex flex-wrap gap-1.5">
            <For each={msg().attachments ?? []}>
              {(att) => <Badge label={att.name} tone="neutral" />}
            </For>
          </div>
        </Show>
        {msg().text}
      </div>

      <div class="flex items-center gap-2">
        <MessageTime at={msg().at_ms} />
        <Show when={props.row.queued || props.row.delivery}>
          <Badge label={props.row.delivery?.label || '队列中'} tone="attn" />
          <Show when={props.row.delivery?.cancelInputId}>
            {(inputId) => (
              <button
                type="button"
                onClick={() => props.onCancelQueuedInput(inputId())}
                class="cursor-pointer text-[11px] text-muted hover:text-bad"
              >
                取消发送
              </button>
            )}
          </Show>
        </Show>
        <FlatActionRow actions={actions()} align="right" alwaysVisible={copied()} />
      </div>
    </div>
  )
}

// ── Notification Row ─────────────────────────────────────────────────────────

function NotificationRowView(props: { readonly row: TimelineNotificationRow }): JSX.Element {
  return (
    <div class="mx-auto w-full max-w-[740px] px-5 py-1.5">
      <div class="rounded-[8px] border border-line bg-hover-paper px-3 py-2 text-[12px] leading-[1.5] text-muted">
        <span class="mr-1.5 font-medium text-title">系统通知</span>
        {props.row.message.text}
      </div>
    </div>
  )
}

// ── Turn Row (with direct liveBlock tail subscription) ───────────────────────

function TurnSegmentView(props: {
  readonly seg: TimelineTurnSegment
  readonly store: MinarStore
  readonly liveReasoningDelta?: string
  readonly liveTextDelta?: string
  readonly onLoadDeferredTool: (seq: string) => void
  readonly onSkipPrefetch: (callId: string) => void
  readonly onOpenSubagent?: (childId: string) => void
}): JSX.Element {
  switch (props.seg.kind) {
    case 'reasoning':
      return (
        <ReasoningSegmentView
          seg={props.seg}
          store={props.store}
          liveDelta={props.liveReasoningDelta}
        />
      )
    case 'text': {
      const seg = props.seg
      const content = (): string =>
        props.liveTextDelta ? `${seg.text}${props.liveTextDelta}` : seg.text
      return (
        <MarkdownView
          content={content()}
          streaming={Boolean(seg.streaming || props.liveTextDelta)}
        />
      )
    }
    case 'tool':
      return (
        <ToolRowView
          tool={props.seg.tool}
          foldKey={props.seg.foldKey}
          store={props.store}
          onLoadDeferredTool={props.onLoadDeferredTool}
          onSkipPrefetch={props.onSkipPrefetch}
          onOpenSubagent={props.onOpenSubagent}
        />
      )
    case 'group':
      return (
        <ToolGroupSegmentView
          seg={props.seg}
          store={props.store}
          onLoadDeferredTool={props.onLoadDeferredTool}
          onSkipPrefetch={props.onSkipPrefetch}
          onOpenSubagent={props.onOpenSubagent}
        />
      )
    case 'message': {
      const callId = props.seg.callId
      return (
        <Show when={props.seg.tool}>
          {(t) => (
            <ToolRowView
              tool={t()}
              foldKey={`msg:${callId}`}
              store={props.store}
              onLoadDeferredTool={props.onLoadDeferredTool}
              onSkipPrefetch={props.onSkipPrefetch}
              onOpenSubagent={props.onOpenSubagent}
            />
          )}
        </Show>
      )
    }
    case 'report':
      return (
        <div class="rounded-[8px] border border-line bg-hover-paper px-3.5 py-2.5">
          <MarkdownView content={props.seg.text} />
        </div>
      )
    case 'window':
      return (
        <div class="my-1.5 flex items-center gap-2 text-[11px] text-muted select-none">
          <div class="h-px flex-1 bg-line" />
          <span>{props.seg.detail || '新建上下文窗口'}</span>
          <div class="h-px flex-1 bg-line" />
        </div>
      )
  }
}

function TurnRowView(props: {
  readonly row: TimelineTurnRow
  readonly sessionId: string
  readonly store: MinarStore
  readonly pinned: boolean
  readonly onLoadDeferredTool: (seq: string) => void
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onSkipPrefetch: (callId: string) => void
  readonly onOpenSubagent?: (childId: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
  readonly onContinueTurn: () => void
}): JSX.Element {
  const [copied, copy] = useCopyFlag()

  // Direct fine-grained liveBlock subscription: streaming deltas update ONLY this tail.
  const liveBlock = createMemo(() => {
    const msgId = props.row.liveTailMessageId
    if (!msgId) return undefined
    return props.store.liveBlock(props.sessionId, msgId)()
  })

  const liveTail = createMemo(() => sliceLiveTail(liveBlock(), props.row.liveTailOffsets))

  const tailMergesIntoLastReasoning = createMemo(() => {
    const msgId = props.row.liveTailMessageId
    const last = props.row.segments[props.row.segments.length - 1]
    return Boolean(msgId && last && last.kind === 'reasoning' && last.messageId === msgId)
  })

  const tailMergesIntoLastText = createMemo(() => {
    const msgId = props.row.liveTailMessageId
    const last = props.row.segments[props.row.segments.length - 1]
    return Boolean(msgId && last && last.kind === 'text' && last.messageId === msgId)
  })

  const liveTailReasoningFoldKey = createMemo(() => {
    const msgId = props.row.liveTailMessageId
    if (!msgId) return `thinking:${props.row.anchorId}`
    const alreadyHasReasoningForMsg = props.row.segments.some(
      (s) => s.kind === 'reasoning' && s.messageId === msgId,
    )
    return alreadyHasReasoningForMsg ? `thinking:${msgId}:tail` : `thinking:${msgId}`
  })

  const copyableText = createMemo(() => {
    const parts: string[] = []
    for (const seg of props.row.segments) {
      if (seg.kind === 'text' || seg.kind === 'report') parts.push(seg.text)
    }
    const tail = liveTail()
    if (tail?.text) parts.push(tail.text)
    return parts.join('\n\n').trim()
  })

  const footerActions = createMemo<readonly FlatActionDef[]>(() => {
    const list: FlatActionDef[] = []
    const text = copyableText()
    if (text) {
      list.push({
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? '已复制' : '复制',
        onPress: () => copy(text),
      })
    }
    const footer = props.row.footerMessage
    if (footer) {
      list.push({
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? '取消置顶' : '置顶',
        active: props.pinned,
        onPress: () => props.onTogglePin(footer.message_id, !props.pinned),
      })
      if (footer.seq) {
        const seq = footer.seq
        list.push({
          id: 'fork',
          iconName: 'fork',
          label: COPY.branchChat,
          onPress: () => props.onForkMessage(seq),
        })
      }
    }
    return list
  })

  const modelLabel = createMemo(() => {
    const raw =
      props.row.model ??
      props.row.footerMessage?.actualModel ??
      props.row.footerMessage?.selectedModel
    return raw ? shortModelLabel(raw, [...props.store.availableModels()]) : ''
  })

  return (
    <div
      data-testid={`turn-row-${props.row.anchorId}`}
      class="group/msg mx-auto flex w-full max-w-[740px] flex-col gap-2 px-5 pt-0.5 pb-2"
    >
      <For each={props.row.leadingNotices}>
        {(notice) => (
          <div class="rounded-[8px] border border-attn-border bg-attn-bg px-3 py-1.5 text-[12px] text-attn-text">
            {notice}
          </div>
        )}
      </For>

      <Show when={props.row.preparation.length > 0}>
        <div class="flex flex-col gap-0.5">
          <For each={props.row.preparation}>
            {(tool) => (
              <ToolRowView
                tool={tool}
                foldKey={`prep:${tool.callId}`}
                store={props.store}
                onLoadDeferredTool={props.onLoadDeferredTool}
                onSkipPrefetch={props.onSkipPrefetch}
                onOpenSubagent={props.onOpenSubagent}
              />
            )}
          </For>
        </div>
      </Show>

      <For each={props.row.segments}>
        {(seg, idx) => {
          const isLast = (): boolean => idx() === props.row.segments.length - 1
          return (
            <TurnSegmentView
              seg={seg}
              store={props.store}
              liveReasoningDelta={
                isLast() && tailMergesIntoLastReasoning() ? liveTail()?.reasoning : undefined
              }
              liveTextDelta={isLast() && tailMergesIntoLastText() ? liveTail()?.text : undefined}
              onLoadDeferredTool={props.onLoadDeferredTool}
              onSkipPrefetch={props.onSkipPrefetch}
              onOpenSubagent={props.onOpenSubagent}
            />
          )
        }}
      </For>

      {/* Live uncommitted streaming tail (shares unified 26px ThinkingFold so zero layout jump on commit) */}
      <Show
        when={
          liveTail() &&
          ((!tailMergesIntoLastReasoning() && liveTail()?.reasoning) ||
            (!tailMergesIntoLastText() && liveTail()?.text))
        }
      >
        <div data-testid="live-tail" class="flex flex-col gap-1.5">
          <Show when={!tailMergesIntoLastReasoning() && liveTail()?.reasoning}>
            {(reasoning) => (
              <ThinkingFold
                foldKey={liveTailReasoningFoldKey()}
                store={props.store}
                text={reasoning()}
                streaming
              />
            )}
          </Show>
          <Show when={!tailMergesIntoLastText() && liveTail()?.text}>
            {(text) => <MarkdownView content={text()} streaming />}
          </Show>
        </div>
      </Show>

      <Show when={props.row.running && !liveTail() && props.row.segments.length === 0}>
        <div class="flex min-h-[26px] items-center gap-2 px-1.5 py-0.5 text-[12px] text-muted">
          <StatusDot tone="running" size={5} />
          <span>思考中</span>
        </div>
      </Show>

      <For each={props.row.tailNotices}>
        {(notice) => (
          <div class="rounded-[8px] border border-attn-border bg-attn-bg px-3 py-1.5 text-[12px] text-attn-text">
            {notice}
          </div>
        )}
      </For>

      <Show when={props.row.truncation}>
        <div class="flex items-center justify-between gap-2 rounded-[8px] border border-line bg-hover-paper px-3 py-2 text-[12px]">
          <span class="text-muted">回复因输出上限被截断</span>
          <button
            type="button"
            onClick={props.onContinueTurn}
            class="cursor-pointer rounded-[6px] bg-solid px-2.5 py-1 text-[11px] font-medium text-on-solid hover:bg-solid-hover"
          >
            继续生成
          </button>
        </div>
      </Show>

      {/* Quiet footer metadata & flat hover action buttons */}
      <Show
        when={!props.row.running && (footerActions().length > 0 || props.row.usage || modelLabel() || (showTimePref() && props.row.footerMessage?.at_ms))}
      >
        <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
          <FlatActionRow actions={footerActions()} align="left" alwaysVisible={copied()} />
          <div class="flex flex-wrap items-center gap-2 text-[11.5px] leading-none text-muted tabular-nums">
            <MessageTime at={props.row.footerMessage?.at_ms} />
            <Show when={modelLabel()}>
              <span class="inline-flex h-5 items-center leading-none">{modelLabel()}</span>
            </Show>
            <Show when={props.row.usage}>
              {(u) => (
                <TurnUsageChip
                  usage={u()}
                  onClick={() => {
                    const rid = props.row.runId
                    if (rid) props.onOpenRunReceipt?.(props.sessionId, rid)
                  }}
                />
              )}
            </Show>
            <For each={props.row.quota ?? []}>{(q) => <span class="tabular-nums">{q}</span>}</For>
          </div>
        </div>
      </Show>
    </div>
  )
}

// ── Legacy Assistant Row ─────────────────────────────────────────────────────

function AssistantRowView(props: {
  readonly row: TimelineAssistantRow
  readonly sessionId: string
  readonly store: MinarStore
  readonly pinned: boolean
  readonly onLoadDeferredMessage: (messageId: string, field: 'text' | 'reasoning') => void
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
}): JSX.Element {
  const [copied, copy] = useCopyFlag()
  const msg = () => props.row.message
  const thinkKey = () => `thinking:${msg().message_id}`

  const actions = createMemo<readonly FlatActionDef[]>(() => {
    const list: FlatActionDef[] = [
      {
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? '已复制' : '复制',
        onPress: () => copy(props.row.cleanText),
      },
      {
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? '取消置顶' : '置顶',
        active: props.pinned,
        onPress: () => props.onTogglePin(msg().message_id, !props.pinned),
      },
    ]
    const msgSeq = msg().seq
    if (msgSeq) {
      list.push({
        id: 'fork',
        iconName: 'fork',
        label: COPY.branchChat,
        onPress: () => props.onForkMessage(msgSeq),
      })
    }
    return list
  })

  return (
    <div
      data-testid={`assistant-row-${msg().message_id}`}
      class="group/msg mx-auto flex w-full max-w-[740px] flex-col gap-2 px-5 py-2"
    >
      <Show when={msg().reasoning || msg().reasoningDeferred}>
        <ThinkingFold
          foldKey={thinkKey()}
          store={props.store}
          text={msg().reasoning ?? ''}
          deferred={msg().reasoningDeferred}
          onLoadFull={() => props.onLoadDeferredMessage(msg().message_id, 'reasoning')}
        />
      </Show>

      <Show
        when={!msg().contentDeferred || props.row.cleanText}
        fallback={
          <button
            type="button"
            onClick={() => props.onLoadDeferredMessage(msg().message_id, 'text')}
            class="self-start cursor-pointer rounded-[6px] border border-edge bg-raised px-2.5 py-1 text-[12px] text-title hover:bg-hover-raised"
          >
            加载完整正文
          </button>
        }
      >
        <Show when={props.row.cleanText}>
          <MarkdownView content={props.row.cleanText} />
        </Show>
      </Show>

      <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
        <FlatActionRow actions={actions()} align="left" alwaysVisible={copied()} />
        <MessageTime at={msg().at_ms} />
        <Show when={props.row.usage}>
          {(u) => (
            <TurnUsageChip
              usage={u()}
              onClick={() => {
                const rid = props.row.runId
                if (rid) props.onOpenRunReceipt?.(props.sessionId, rid)
              }}
            />
          )}
        </Show>
      </div>
    </div>
  )
}

// ── Standalone Live Row ──────────────────────────────────────────────────────

function LiveRowView(props: {
  readonly row: TimelineLiveRow
  readonly store: MinarStore
}): JSX.Element {
  const block = createMemo(() => props.store.liveBlock(props.row.sessionId, props.row.messageId)())

  return (
    <Show when={block()}>
      {(b) => (
        <div
          data-testid={`live-row-${props.row.messageId}`}
          class="mx-auto flex w-full max-w-[740px] flex-col gap-1.5 px-5 py-2"
        >
          <Show when={b().reasoning}>
            {(reasoning) => (
              <ThinkingFold
                foldKey={`thinking:${props.row.messageId}`}
                store={props.store}
                text={reasoning()}
                streaming
              />
            )}
          </Show>
          <Show when={b().text}>
            <MarkdownView content={b().text} streaming />
          </Show>
          <Show when={!b().reasoning && !b().text}>
            <div class="flex min-h-[26px] items-center gap-2 px-1.5 py-0.5 text-[12px] text-muted">
              <StatusDot tone="running" size={5} />
              <span>思考中</span>
            </div>
          </Show>
        </div>
      )}
    </Show>
  )
}

// ── Row Dispatcher ───────────────────────────────────────────────────────────

export function TimelineRowView(props: TimelineRowViewProps): JSX.Element {
  switch (props.row.kind) {
    case 'user':
      return (
        <UserRowView
          row={props.row}
          sessionId={props.sessionId}
          pinned={props.isMessagePinned(props.row.messageId)}
          onTogglePin={props.onTogglePin}
          onForkMessage={props.onForkMessage}
          onRevertMessage={props.onRevertMessage}
          onCancelQueuedInput={props.onCancelQueuedInput}
        />
      )
    case 'notification':
      return <NotificationRowView row={props.row} />
    case 'turn':
      return (
        <TurnRowView
          row={props.row}
          sessionId={props.sessionId}
          store={props.store}
          pinned={
            props.row.footerMessage
              ? props.isMessagePinned(props.row.footerMessage.message_id)
              : false
          }
          onLoadDeferredTool={props.onLoadDeferredTool}
          onTogglePin={props.onTogglePin}
          onForkMessage={props.onForkMessage}
          onSkipPrefetch={props.onSkipPrefetch}
          onOpenSubagent={props.onOpenSubagent}
          onOpenRunReceipt={props.onOpenRunReceipt}
          onContinueTurn={props.onContinueTurn}
        />
      )
    case 'assistant':
      return (
        <AssistantRowView
          row={props.row}
          sessionId={props.sessionId}
          store={props.store}
          pinned={props.isMessagePinned(props.row.messageId)}
          onLoadDeferredMessage={props.onLoadDeferredMessage}
          onTogglePin={props.onTogglePin}
          onForkMessage={props.onForkMessage}
          onOpenRunReceipt={props.onOpenRunReceipt}
        />
      )
    case 'live':
      return <LiveRowView row={props.row} store={props.store} />
  }
}
