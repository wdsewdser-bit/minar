import { type Accessor, createMemo, createSignal, For, type JSX, onCleanup, Show } from 'solid-js'
import { copyText } from '../../../web/src/lib/clipboard.ts'
import { formatBytes } from '../../../web/src/lib/format/bytes.ts'
import { bi } from '../theme/i18n.ts'
import { modelMismatch } from '../protocol/features/providers/providerStatus.ts'
import { showTimePref } from '../../../web/src/lib/prefs.ts'
import { formatExactTime, formatTime } from '../../../web/src/lib/format/time.ts'
import type { MinarStore } from '../kernel/store.ts'
import {
  sliceLiveTail,
  reasoningSegmentKey,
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
import type { InputWithdrawal } from '../protocol/features/timeline/withdrawInput.ts'
import { prefetchSummary } from '../protocol/features/timeline/prefetch.ts'
import type { StateMark } from '../protocol/lib/labels.ts'
import type { TimelineMessage, TurnUsageSummary } from '../protocol/types.ts'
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
import { timelineNoticeText } from './timelineNotice.ts'
import './timeline-parity.css'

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
  readonly onLoadDeferredMessage: (messageId: string, field: 'text' | 'reasoning') => Promise<void> | void
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onRevertMessage?: (target: TimelineRevertTarget) => void
  readonly onCancelQueuedInput: (inputId: string) => Promise<InputWithdrawal>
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
  readonly disabled?: boolean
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
      role="toolbar" aria-label={bi('Message actions','消息操作')}
      class={`timeline-message-actions flex flex-wrap items-center gap-0.5 transition-opacity duration-100 ${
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
            disabled={act.disabled}
            class="timeline-message-action"
            tooltip={act.label}
            testID={act.testID ?? `message-action-${act.id}`}
            accessibilityLabel={act.label}
            onPress={act.onPress}
          />
        )}
      </For>
    </div>
  )
}

function useCopyFlag(): readonly [Accessor<boolean>, (text: string) => void, Accessor<string>] {
  const [copied,setCopied]=createSignal(false)
  const [feedback,setFeedback]=createSignal('')
  let timer: ReturnType<typeof setTimeout> | undefined
  onCleanup(()=>{ if(timer!==undefined) clearTimeout(timer) })
  const copy = (text:string):void => {
    if (!text) return
    void copyText(text).then(ok => {
      setCopied(ok)
      setFeedback(ok ? '' : bi('Not copied: clipboard unavailable','未复制：剪贴板不可用'))
      if(timer!==undefined)clearTimeout(timer)
      timer=setTimeout(()=>{setCopied(false);setFeedback('')},2200)
    }).catch(()=>setFeedback(bi('Not copied: clipboard unavailable','未复制：剪贴板不可用')))
  }
  return [copied,copy,feedback]
}

function PinnedMarker() {
  return <span data-testid="message-pinned-mark" class="inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-accent">
    <Icon name="pin" size={12} /> {bi('Pinned','已置顶')}
  </span>
}

function MessageMarkers(props:{readonly message:TimelineMessage|undefined}):JSX.Element {
  const m=()=>props.message
  const mismatch=()=>modelMismatch(m()?.selectedModel,m()?.actualModel)
  return <>
    <Show when={mismatch()}>
      <div data-testid="message-model-mismatch" role="alert" class="flex min-w-0 items-center gap-2 rounded-[8px] border border-attn-border bg-attn-bg px-3 py-1.5 text-[12px] text-attn-text">
        <Icon name="alert" size={14}/>
        <span class="min-w-0 break-all">{bi('Another model answered:','实际响应模型不同：')} {m()?.selectedModel} → {m()?.actualModel}</span>
      </div>
    </Show>
    <Show when={m()?.status==='failed'||m()?.status==='uncertain'||m()?.status==='partial'}>
      <div data-testid="message-outcome" role="alert" class="w-full rounded-[8px] border border-line bg-hover-paper px-3 py-1.5 text-[12px] text-attn-text break-words">
        {m()?.status==='uncertain'?bi('Outcome unconfirmed. Check before sending again.','结果未确认，请检查后再发送。'):
          m()?.status==='partial'?bi('Answer arrived, but a later step failed.','回复已收到，但后续步骤失败。'):bi('Turn failed.','本轮失败。')}
        <Show when={m()?.failureReason}><div class="mt-1 whitespace-pre-wrap text-muted">{m()?.failureReason}</div></Show>
      </div>
    </Show>
    <Show when={m()?.failureReason!=='quota_paused'&&(m()?.status==='interrupted'||m()?.status==='cancelled')}>
      <span data-testid="message-interrupted" class="text-[11px] text-muted">{bi('Interrupted','已中断')}</span>
    </Show>
  </>
}

function AttachmentCards(props:{readonly message:TimelineMessage}):JSX.Element {
  return <Show when={props.message.attachments?.length}>
    <div class="mt-2 flex min-w-0 flex-wrap gap-2">
      <For each={props.message.attachments}>{a=>{
        const url=()=>'/api/sessions/'+encodeURIComponent(a.session_id)+'/attachments/'+encodeURIComponent(a.id)
        const isImage=()=>a.blob.media_type.startsWith('image/')
        return <a data-testid={`message-attachment-${a.id}`} href={url()} target="_blank" rel="noopener noreferrer"
          download={!isImage()?a.name:undefined} title={a.name}
          class="flex min-w-0 max-w-full flex-col gap-1 rounded-[8px] border border-line bg-raised p-2 text-[11px] text-ink no-underline hover:border-edge">
          <Show when={isImage()} fallback={<Icon name="file" size={18} class="text-muted"/>}>
            <img src={url()} loading="lazy" alt={a.name} class="max-h-[120px] max-w-full rounded-[5px] object-contain"/>
          </Show>
          <span class="max-w-full break-all font-medium">{a.name}</span>
          <Show when={typeof a.blob.bytes==='number'}><span class="text-muted">{formatBytes(a.blob.bytes)}</span></Show>
          <Show when={isImage()&&props.message.attachmentDelivery==='skipped'}>
            <span class="text-attn-text">{bi('Picture not delivered','图片未发送给模型')}</span>
          </Show>
        </a>
      }}</For>
    </div>
  </Show>
}

function LoadFullText(props:{readonly message:TimelineMessage|undefined;readonly onLoad:(id:string,field:'text')=>Promise<void>|void}):JSX.Element {
  const [loading,setLoading]=createSignal(false)
  const [error,setError]=createSignal('')
  const load=async()=>{
    const m=props.message
    if(!m||loading())return
    setLoading(true);setError('')
    try{await props.onLoad(m.message_id,'text')}catch{setError(bi('Could not load the full text. Try again.','完整文本加载失败，请重试。'))}
    finally{setLoading(false)}
  }
  return <Show when={props.message?.contentDeferred}>
    <button type="button" data-testid="message-load-full" disabled={loading()} onClick={()=>void load()}
      class="self-start cursor-pointer rounded-[6px] border border-edge bg-raised px-2.5 py-1 text-[12px] text-title hover:bg-hover-raised disabled:opacity-45">
      {loading()?bi('Loading…','正在加载…'):bi('Load the full text','加载完整文本')}
    </button>
    <Show when={error()}><span role="alert" class="text-[11px] text-bad">{error()}</span></Show>
  </Show>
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
            <Badge label={bi("Background","后台")} tone="running" />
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
            {bi("View subagent","查看子代理")}
          </button>
        </Show>

        <Show when={isPrefetch() && t().running}>
          <button
            type="button"
            onClick={() => props.onSkipPrefetch(t().callId)}
            class="shrink-0 cursor-pointer rounded-[5px] px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover-paper hover:text-title"
          >
            {bi("Skip","跳过")}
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
            <div class="text-[11.5px] text-muted">{t().running ? bi('Running…','正在执行…') : bi('No output','无输出内容')}</div>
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
  readonly liveTokens?: number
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
      tokens={props.liveTokens}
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
  // Metric and tool-state refreshes create new view models, but their
  // children are the same operations. A remount replays the disclosure's
  // fade-in animation and discards the reader's selection.
  const groupKeys = createMemo(() => props.seg.items.map(child => child.key))
  const groupByKey = createMemo(() => new Map(props.seg.items.map(child => [child.key, child])))
  const label = (): string => {
    const s = props.seg
    if (s.runningCount > 0) return bi(`Running ${s.totalCount} operations`,`正在执行 ${s.totalCount} 项操作`)
    if (s.failedCount > 0) return bi(`${s.totalCount} operations (${s.failedCount} failed)`,`已执行 ${s.totalCount} 项操作（${s.failedCount} 项失败）`)
    return bi(`${s.totalCount} operations complete`,`已执行 ${s.totalCount} 项操作`)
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
          <For each={groupKeys()}>
            {(key) => (
              <Show when={groupByKey().get(key)}>
                {(child) => <TurnSegmentView
                  seg={child()}
                  store={props.store}
                  onLoadDeferredTool={props.onLoadDeferredTool}
                  onSkipPrefetch={props.onSkipPrefetch}
                  onOpenSubagent={props.onOpenSubagent}
                />}
              </Show>
            )}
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
  readonly running: boolean
  readonly onLoadDeferredMessage: TimelineRowViewProps['onLoadDeferredMessage']
  readonly pinned: boolean
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onRevertMessage?: (target: TimelineRevertTarget) => void
  readonly onCancelQueuedInput: (inputId: string) => Promise<InputWithdrawal>
}): JSX.Element {
  const [copied, copy, copyFeedback] = useCopyFlag()
  const msg = () => props.row.message
  const [withdrawal,setWithdrawal]=createSignal<InputWithdrawal|'busy'>()
  const withdraw=async(id:string)=>{
    if(withdrawal()==='busy'||withdrawal()==='cancelled'||withdrawal()==='not_pending')return
    setWithdrawal('busy')
    try{setWithdrawal(await props.onCancelQueuedInput(id))}catch{setWithdrawal('unconfirmed')}
  }
  const deliveryLabel=()=>{
    if(withdrawal()==='cancelled')return bi('Withdrawn / not delivered','已撤回 / 未送达')
    if(withdrawal()==='not_pending')return bi('Not withdrawn: no longer pending','未撤回：消息已不在队列中')
    if(withdrawal()==='unconfirmed')return bi('Withdrawal unconfirmed. Check message state.','撤回未确认，请检查消息状态。')
    return props.row.delivery?.label||bi('Queued','队列中')
  }

  const actions = createMemo<readonly FlatActionDef[]>(() => {
    const list: FlatActionDef[] = [
      {
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? bi('Copied','已复制') : bi('Copy','复制'),
        disabled: Boolean(msg().contentDeferred),
        onPress: () => copy(msg().text),
      },
      {
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? bi('Unpin','取消置顶') : bi('Pin','置顶'),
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
        label: bi('Revert to here','回滚至此'),
        disabled: props.running || !props.row.turnNumber,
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
      <MessageMarkers message={msg()}/>
      <div class="timeline-user-bubble max-w-[84%] rounded-[var(--ui-radius-bubble)] bg-bubble px-4 py-2.5 text-[14.5px] leading-[1.6] whitespace-pre-wrap break-words text-title">
        {msg().text}
        <AttachmentCards message={msg()}/>
      </div>
      <LoadFullText message={msg()} onLoad={props.onLoadDeferredMessage}/>
      <Show when={copyFeedback()}><span role="status" class="text-[11px] text-bad">{copyFeedback()}</span></Show>
      <div class="flex min-w-0 flex-wrap items-center justify-end gap-2">
        <Show when={props.pinned}><PinnedMarker/></Show>
        <MessageTime at={msg().at_ms} />
        <Show when={props.row.queued || props.row.delivery || withdrawal()}>
          <Badge label={deliveryLabel()} tone="attn" />
          <Show when={withdrawal()!=='cancelled'&&withdrawal()!=='not_pending'&&props.row.delivery?.cancelInputId}>
            {(inputId) => (
              <button
                type="button"
                disabled={withdrawal()==='busy'} data-testid="message-withdraw" onClick={()=>void withdraw(inputId() as string)}
                class="cursor-pointer text-[11px] text-muted hover:text-bad"
              >
                {withdrawal()==='busy'?bi('Withdrawing…','正在撤回…'):bi('Withdraw message','取消发送')}
              </button>
            )}
          </Show>
        </Show>
        <Show when={withdrawal()==='cancelled'&&!msg().contentDeferred}>
          <button type="button" data-testid="withdrawn-copy" onClick={()=>copy(msg().text)} class="rounded-[6px] border border-line px-2 py-1 text-[11px] text-muted">{bi('Copy the text','复制文本')}</button>
        </Show>
        <FlatActionRow actions={actions()} align="right" alwaysVisible={copied()} />
      </div>
    </div>
  )
}

// ── Notification Row ─────────────────────────────────────────────────────────

function NotificationRowView(props: { readonly row: TimelineNotificationRow; readonly onLoadDeferredMessage:TimelineRowViewProps['onLoadDeferredMessage'] }): JSX.Element {
  const [open,setOpen]=createSignal(false)
  const m=()=>props.row.message
  const label=()=>m().notification?.kind==='job.bridge'?bi('Background job','后台任务'):bi('System notice','系统通知')
  const preview=()=>m().notification?.jobs?.map(j=>j.summary).filter(Boolean).join(' / ')||m().text.split(/\r?\n/).find(x=>x.trim())||''
  return (
    <div class="mx-auto min-w-0 w-full max-w-[740px] px-5 py-1.5" data-testid="system-notice">
      <button type="button" aria-expanded={open()} data-testid="system-notice-toggle" onClick={()=>setOpen(v=>!v)}
        class="flex min-w-0 w-full items-center gap-2 rounded-[8px] border border-line bg-hover-paper px-3 py-2 text-left text-[12px] text-muted hover:text-title">
        <Icon name={open()?'down':'chevron'} size={12} class="shrink-0"/>
        <span class="shrink-0 font-medium text-title">{label()}</span>
        <span class="min-w-0 flex-1 truncate">{timelineNoticeText(preview())}</span>
        <MessageTime at={m().at_ms}/>
      </button>
      <Show when={open()}>
        <div class="min-w-0 max-h-[360px] overflow-auto rounded-b-[8px] border border-line p-3 text-[12px] text-muted">
          <div class="whitespace-pre-wrap break-words">{m().text}</div>
          <LoadFullText message={m()} onLoad={props.onLoadDeferredMessage}/>
        </div>
      </Show>
    </div>
  )
}

// ── Turn Row (with direct liveBlock tail subscription) ───────────────────────

function TurnSegmentView(props: {
  readonly seg: TimelineTurnSegment
  readonly store: MinarStore
  readonly liveReasoningDelta?: string
  readonly liveThinkingTokens?: number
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
          liveTokens={props.liveThinkingTokens}
        />
      )
    case 'text': {
      const seg = () => props.seg as Extract<TimelineTurnSegment, {kind: 'text'}>
      const content = (): string =>
        props.liveTextDelta ? `${seg().text}${props.liveTextDelta}` : seg().text
      return (
        <MarkdownView
          content={content()}
          streaming={Boolean(seg().streaming || props.liveTextDelta)}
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
          <span>{props.seg.detail || bi('New context window','新建上下文窗口')}</span>
          <div class="h-px flex-1 bg-line" />
        </div>
      )
  }
}

function TurnRowView(props: {
  readonly row: TimelineTurnRow
  readonly sessionId: string
  readonly onLoadDeferredMessage: TimelineRowViewProps['onLoadDeferredMessage']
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
  const [copied, copy, copyFeedback] = useCopyFlag()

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
    return Boolean(msgId && last && last.kind === 'text' && last.messageId === msgId &&
      !liveTail()?.reasoning && !liveTail()?.thinkingTokens)
  })

  const liveTailReasoningFoldKey = createMemo(() => {
    const msgId = props.row.liveTailMessageId
    if (!msgId) return `thinking:${props.row.anchorId}`
    const ordinal = props.row.segments.reduce((n, seg) =>
      n + (seg.kind === 'reasoning' && seg.messageId === msgId ? 1 :
        seg.kind === 'group' ? seg.items.filter(item => item.kind === 'reasoning' && item.messageId === msgId).length : 0), 0)
    return reasoningSegmentKey(msgId, ordinal)
  })

  const uncommittedReasoning = createMemo(() => Boolean(
    !tailMergesIntoLastReasoning() && liveTail() &&
    (liveTail()?.reasoning || liveTail()?.thinkingTokens)
  ))
  const renderedSegments = createMemo<readonly TimelineTurnSegment[]>(() => {
    if (!uncommittedReasoning()) return props.row.segments
    const key = liveTailReasoningFoldKey()
    return [...props.row.segments, {
      kind: 'reasoning', key, foldKey: key, messageId: props.row.liveTailMessageId ?? '',
      text: '', preview: '', blocks: [], streaming: true,
    }]
  })
  const segmentKeys = createMemo(() => renderedSegments().map(s => s.key))
  const segmentByKey = createMemo(() => new Map(renderedSegments().map(s => [s.key, s])))
  const preparationKeys = createMemo(() => props.row.preparation.map(tool => tool.callId))
  const preparationByKey = createMemo(() => new Map(props.row.preparation.map(tool => [tool.callId, tool])))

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
    if (text || props.row.footerMessage?.contentDeferred) {
      list.push({
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? bi('Copied','已复制') : bi('Copy','复制'),
        disabled: Boolean(props.row.footerMessage?.contentDeferred),
        onPress: () => copy(text),
      })
    }
    const footer = props.row.footerMessage
    if (footer) {
      list.push({
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? bi('Unpin','取消置顶') : bi('Pin','置顶'),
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
            {timelineNoticeText(notice)}
          </div>
        )}
      </For>

      <Show when={props.row.preparation.length > 0}>
        <div class="flex flex-col gap-0.5">
          <For each={preparationKeys()}>
            {(key) => (
              <Show when={preparationByKey().get(key)}>
                {(tool) => <ToolRowView
                  tool={tool()}
                  foldKey={`prep:${key}`}
                  store={props.store}
                  onLoadDeferredTool={props.onLoadDeferredTool}
                  onSkipPrefetch={props.onSkipPrefetch}
                  onOpenSubagent={props.onOpenSubagent}
                />}
              </Show>
            )}
          </For>
        </div>
      </Show>

      <For each={segmentKeys()}>
        {(key) => (
          <Show when={segmentByKey().get(key)}>
            {(seg) => {
              const isLiveReasoning = () => {
                const current = seg()
                return current.kind === 'reasoning' &&
                  current.messageId === props.row.liveTailMessageId &&
                  key === segmentKeys().at(-1)
              }
              return <TurnSegmentView
                seg={seg()}
                store={props.store}
                liveReasoningDelta={isLiveReasoning() ? liveTail()?.reasoning : undefined}
                liveThinkingTokens={isLiveReasoning() ? liveTail()?.thinkingTokens : undefined}
                liveTextDelta={key === segmentKeys().at(-1) && tailMergesIntoLastText() ? liveTail()?.text : undefined}
                onLoadDeferredTool={props.onLoadDeferredTool}
                onSkipPrefetch={props.onSkipPrefetch}
                onOpenSubagent={props.onOpenSubagent}
              />
            }}
          </Show>
        )}
      </For>

      <Show when={!tailMergesIntoLastText() && liveTail()?.text}>
        {(text) => <MarkdownView content={text()} streaming />}
      </Show>

      <Show when={props.row.running && !liveTail()?.text && renderedSegments().length === 0}>
        <div class="flex h-[26px] items-center gap-2 px-1.5 py-0.5 text-[12px] text-muted">
          <StatusDot tone="running" size={5} />
          <span>{bi("Thinking","思考中")}</span>
        </div>
      </Show>

      <For each={props.row.tailNotices}>
        {(notice) => (
          <div class="rounded-[8px] border border-attn-border bg-attn-bg px-3 py-1.5 text-[12px] text-attn-text">
            {timelineNoticeText(notice)}
          </div>
        )}
      </For>

      <Show when={props.row.truncation}>
        <div class="flex items-center justify-between gap-2 rounded-[8px] border border-line bg-hover-paper px-3 py-2 text-[12px]">
          <span class="text-muted">{bi("Reply truncated by output limit","回复因输出上限被截断")}</span>
          <button
            type="button"
            onClick={props.onContinueTurn}
            class="cursor-pointer rounded-[6px] bg-solid px-2.5 py-1 text-[11px] font-medium text-on-solid hover:bg-solid-hover"
          >
            {bi("Continue","继续生成")}
          </button>
        </div>
      </Show>

      <MessageMarkers message={props.row.footerMessage}/>
      <LoadFullText message={props.row.footerMessage} onLoad={props.onLoadDeferredMessage}/>
      <Show when={props.row.footerMessage && !props.row.footerMessage.reasoning && (props.row.footerMessage.rawThinkingTokens??0)>0}>
        <ThinkingFold foldKey={`thinking:${props.row.footerMessage!.message_id}:metadata`} store={props.store} text="" tokens={props.row.footerMessage!.rawThinkingTokens}/>
      </Show>
      <Show when={copyFeedback()}><span role="status" class="text-[11px] text-bad">{copyFeedback()}</span></Show>
      {/* Quiet footer metadata & flat hover action buttons */}
      <Show
        when={!props.row.running && (footerActions().length > 0 || props.row.usage || modelLabel() || (showTimePref() && props.row.footerMessage?.at_ms))}
      >
        <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
          <FlatActionRow actions={footerActions()} align="left" alwaysVisible={copied()} />
          <div class="flex flex-wrap items-center gap-2 text-[11.5px] leading-none text-muted tabular-nums">
            <Show when={props.pinned}><PinnedMarker/></Show>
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
  readonly onLoadDeferredMessage: (messageId: string, field: 'text' | 'reasoning') => Promise<void> | void
  readonly onTogglePin: (messageId: string, pinned: boolean) => void
  readonly onForkMessage: (seq: string) => void
  readonly onOpenRunReceipt?: (sessionId: string, runId: string) => void
}): JSX.Element {
  const [copied, copy, copyFeedback] = useCopyFlag()
  const msg = () => props.row.message
  const thinkKey = () => `thinking:${msg().message_id}`

  const actions = createMemo<readonly FlatActionDef[]>(() => {
    const list: FlatActionDef[] = [
      {
        id: 'copy',
        iconName: copied() ? 'check' : 'copy',
        label: copied() ? bi('Copied','已复制') : bi('Copy','复制'),
        disabled: Boolean(msg().contentDeferred),
        onPress: () => copy(props.row.cleanText),
      },
      {
        id: 'pin',
        iconName: 'pin',
        label: props.pinned ? bi('Unpin','取消置顶') : bi('Pin','置顶'),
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
      <MessageMarkers message={msg()}/>
      <Show when={msg().reasoning || msg().reasoningDeferred || (msg().rawThinkingTokens??0)>0}>
        <ThinkingFold
          foldKey={thinkKey()}
          store={props.store}
          text={msg().reasoning ?? ''}
          deferred={msg().reasoningDeferred}
          tokens={msg().rawThinkingTokens}
          onLoadFull={() => props.onLoadDeferredMessage(msg().message_id, 'reasoning')}
        />
      </Show>

      <Show when={props.row.cleanText}><MarkdownView content={props.row.cleanText}/></Show>
      <LoadFullText message={msg()} onLoad={props.onLoadDeferredMessage}/>
      <Show when={copyFeedback()}><span role="status" class="text-[11px] text-bad">{copyFeedback()}</span></Show>
      <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
        <FlatActionRow actions={actions()} align="left" alwaysVisible={copied()} />
        <Show when={props.pinned}><PinnedMarker/></Show>
        <MessageTime at={msg().at_ms} />
        <Show when={msg().actualModel}><span class="text-[11px] text-muted break-all">{msg().actualModel}</span></Show>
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
          <Show when={b().reasoning || b().thinking_tokens || !b().text}>
            <ThinkingFold
              foldKey={`thinking:${props.row.messageId}`}
              store={props.store}
              text={b().reasoning ?? ''}
              tokens={b().thinking_tokens}
              streaming
            />
          </Show>
          <Show when={b().text}>
            <MarkdownView content={b().text} streaming />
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
          running={props.isSessionRunning()}
          onLoadDeferredMessage={props.onLoadDeferredMessage}
          onTogglePin={props.onTogglePin}
          onForkMessage={props.onForkMessage}
          onRevertMessage={props.onRevertMessage}
          onCancelQueuedInput={props.onCancelQueuedInput}
        />
      )
    case 'notification':
      return <NotificationRowView row={props.row} onLoadDeferredMessage={props.onLoadDeferredMessage}/>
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
          onLoadDeferredMessage={props.onLoadDeferredMessage}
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
