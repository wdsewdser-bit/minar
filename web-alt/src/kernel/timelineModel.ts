import { type Accessor, createMemo } from 'solid-js'
import { modelMismatch } from '../protocol/features/providers/providerStatus.ts'
import { type TruncationInfo, turnTruncation } from '../protocol/features/runs/truncation.ts'
import type { InputDelivery } from '../protocol/features/timeline/inputDelivery.ts'
import { isTurnInput, orderMessages } from '../protocol/features/timeline/messageOrder.ts'
import {
  getSessionTimelineProjection,
  type SessionTimelineProjection,
} from '../protocol/features/timeline/projection.ts'
import { type SquashInfo, squashInfo, squashLabel } from '../protocol/features/timeline/squash.ts'
import {
  type ThinkingBlock,
  thinkingBlocks,
  thinkingPreview,
} from '../protocol/features/timeline/thinkingText.ts'
import {
  isToolFailed,
  isToolRunning,
  type ToolData,
  toolCalls,
} from '../protocol/features/timeline/toolCalls.ts'
import { formatToolDisplay, formatToolOutput } from '../protocol/features/timeline/toolOutput.ts'
import {
  cleanRationale,
  runCodeHint,
  toolStateLabel,
} from '../protocol/features/timeline/toolText.ts'
import { groupTimeline, timelineMark } from '../protocol/features/timeline/toolTimeline.ts'
import {
  callInBackground,
  callRunEnded,
  type FlowSegment,
  type GroupChildSegment,
  resolveGroupFoldKey,
  stripNotes,
  turnFlow,
} from '../protocol/features/timeline/turnFlow.ts'
import { isPreparation, turnParts } from '../protocol/features/timeline/turnParts.ts'
import { turnQuotaByRun } from '../protocol/features/timeline/turnQuota.ts'
import { isWindowSwitch, windowSwitchDetail } from '../protocol/features/timeline/windowSwitch.ts'
import type { StateMark } from '../protocol/lib/labels.ts'
import { toolDisplayName, toolVerb } from '../protocol/lib/toolNames.ts'
import type {
  DurableEvent,
  JobNotification,
  LiveBlock,
  PinnedItem,
  SessionView,
  TimelineMessage,
  TurnQuotaReadings,
  TurnUsageSummary,
} from '../protocol/types.ts'
import type { SessionSignals } from './store.ts'

const EMPTY_EVENTS: DurableEvent[] = []
const EMPTY_STRINGS: readonly string[] = []
const NOTABLE_STATUS = new Set(['failed', 'uncertain', 'partial', 'interrupted', 'cancelled'])

export interface ToolViewModel {
  readonly callId: string
  readonly name: string
  readonly displayName: string
  readonly verb: string
  readonly state: string
  readonly stateLabel: string
  readonly mark: StateMark
  readonly running: boolean
  readonly failed: boolean
  readonly inBackground: boolean
  readonly rationale: string
  readonly runCodeHint: string
  readonly formattedOutput: string | null
  readonly errorText: string | null
  readonly durationMs: number | undefined
  readonly startedAtMs: number | undefined
  readonly replayContent: { sessionId: string; seq: string } | undefined
  readonly raw: ToolData
}

/** Reasoning blocks keep their ordinal through live-to-durable transitions. */
export function reasoningSegmentKey(messageId: string, ordinal: number): string {
  const base = `thinking:${messageId}`
  return ordinal === 0 ? base : `${base}:step:${ordinal}`
}

export interface TimelineReasoningSegment {
  readonly kind: 'reasoning'
  readonly key: string
  readonly foldKey: string
  readonly messageId: string
  readonly text: string
  readonly preview: string
  readonly blocks: readonly ThinkingBlock[]
  readonly streaming: boolean
}

export interface TimelineTextSegment {
  readonly kind: 'text'
  readonly key: string
  readonly messageId: string
  readonly text: string
  readonly streaming: boolean
}

export interface TimelineToolSegment {
  readonly kind: 'tool'
  readonly key: string
  readonly foldKey: string
  readonly callId: string
  readonly tool: ToolViewModel
}

export interface TimelineSubagentMessageSegment {
  readonly kind: 'message'
  readonly key: string
  readonly callId: string
  readonly tool: ToolViewModel | undefined
}

export interface TimelineReportSegment {
  readonly kind: 'report'
  readonly key: string
  readonly callId: string
  readonly text: string
  readonly images?: readonly unknown[]
}

export interface TimelineWindowSegment {
  readonly kind: 'window'
  readonly key: string
  readonly epochId?: string
  readonly detail: string
}

export type TimelineGroupChildSegment = TimelineReasoningSegment | TimelineToolSegment

export interface TimelineGroupSegment {
  readonly kind: 'group'
  readonly key: string
  readonly foldKey: string
  readonly callId: string
  readonly items: readonly TimelineGroupChildSegment[]
  readonly tools: readonly ToolViewModel[]
  readonly timeline: {
    readonly marks: readonly StateMark[]
    readonly more: number
    readonly totalMs: number
  }
  readonly runningCount: number
  readonly failedCount: number
  readonly totalCount: number
  readonly streaming: boolean
}

export type TimelineTurnSegment =
  | TimelineReasoningSegment
  | TimelineTextSegment
  | TimelineToolSegment
  | TimelineSubagentMessageSegment
  | TimelineReportSegment
  | TimelineWindowSegment
  | TimelineGroupSegment

export interface LiveTailOffsets {
  readonly text: number
  readonly reasoning: number
  readonly textStep?: unknown
  readonly step?: unknown
  readonly lastSegmentKind?: FlowSegment['kind']
  readonly lastSegmentMessageId?: string
}

export interface ResolvedLiveTail {
  readonly messageId: string
  readonly text: string
  readonly reasoning: string
  readonly reasoningPreview: string
  readonly thinkingTokens?: number
}

export interface TimelineUserRow {
  readonly kind: 'user'
  readonly id: string
  readonly messageId: string
  readonly message: TimelineMessage
  readonly turnNumber: number
  readonly queued: boolean
  readonly delivery: InputDelivery | undefined
  readonly pinned: boolean
  readonly folded: boolean
}

export interface TimelineNotificationRow {
  readonly kind: 'notification'
  readonly id: string
  readonly messageId: string
  readonly message: TimelineMessage
  readonly notification: JobNotification | undefined
  readonly queued: boolean
}

export interface TimelineTurnRow {
  readonly kind: 'turn'
  readonly id: string
  readonly anchorId: string
  readonly running: boolean
  readonly model: string | undefined
  readonly hasReply: boolean
  readonly preparation: readonly ToolViewModel[]
  readonly segments: readonly TimelineTurnSegment[]
  readonly leadingNotices: readonly string[]
  readonly tailNotices: readonly string[]
  readonly nextTryMs: number | undefined
  readonly truncation: TruncationInfo | null
  readonly usage: TurnUsageSummary | undefined
  readonly quota: readonly string[] | undefined
  readonly runId: string | undefined
  readonly footerMessage: TimelineMessage | undefined
  /** Message ID whose live stream belongs at the tail of this turn; cell subscribes directly to `store.liveBlock`. */
  readonly liveTailMessageId: string | undefined
  readonly liveTailOffsets: LiveTailOffsets | undefined
}

export interface TimelineAssistantRow {
  readonly kind: 'assistant'
  readonly id: string
  readonly messageId: string
  readonly message: TimelineMessage
  readonly cleanText: string
  readonly squash: SquashInfo | undefined
  readonly squashText: string | undefined
  readonly reasoningBlocks: readonly ThinkingBlock[]
  readonly reasoningPreview: string
  readonly pinned: boolean
  readonly folded: boolean
  readonly hasModelMismatch: boolean
  readonly runId: string | undefined
  readonly usage: TurnUsageSummary | undefined
  readonly quota: readonly string[] | undefined
}

export interface TimelineLiveRow {
  readonly kind: 'live'
  readonly id: string
  readonly sessionId: string
  readonly messageId: string
}

export type TimelineRow =
  | TimelineUserRow
  | TimelineNotificationRow
  | TimelineTurnRow
  | TimelineAssistantRow
  | TimelineLiveRow

export interface BuildTimelineRowsInput {
  readonly sessionId: string
  readonly events: readonly DurableEvent[]
  readonly messages: readonly TimelineMessage[]
  readonly activeRunId: string | null
  readonly liveBlockIds?: readonly string[]
  readonly pinnedItems?: readonly PinnedItem[]
  readonly foldedMessageIds?: readonly string[]
  readonly now?: number
  readonly showTurnQuota?: boolean
  readonly turnQuotaReadings?: TurnQuotaReadings
  readonly isFoldOpen?: (key: string) => boolean
}

export interface TimelineModelSnapshot {
  readonly rows: readonly TimelineRow[]
  readonly projection: SessionTimelineProjection
  readonly sessionNotices: readonly string[]
  readonly activeTurnId: string | undefined
}

/**
 * Slices uncommitted streaming suffix for a `<List>` turn cell reading `store.liveBlock(sid, row.liveTailMessageId)()`,
 * preserving `pendingTurnTails`'s exact separator handling without rebuilding `TimelineRow[]` on every token.
 */
export function sliceLiveTail(
  block: LiveBlock | undefined,
  offsets: LiveTailOffsets | undefined,
): ResolvedLiveTail | null {
  if (!block) return null
  if (!offsets) {
    const clean = stripNotes(block.text)
    const reasoning = block.reasoning ?? ''
    if (!clean && !reasoning && !block.thinking_tokens) return null
    return {
      messageId: block.message_id,
      text: clean,
      reasoning,
      reasoningPreview: reasoning ? thinkingPreview(reasoning, true) : '',
      thinkingTokens: block.thinking_tokens,
    }
  }
  const separator =
    offsets.text && offsets.textStep !== offsets.step && block.text[offsets.text] === '\n' ? 1 : 0
  let rawText = block.text.slice(offsets.text + separator)
  if (offsets.lastSegmentKind === 'tool') {
    rawText = rawText.replace(/^\n/, '')
  }
  const text = stripNotes(rawText)
  const reasoning = block.reasoning?.slice(offsets.reasoning) ?? ''
  const thinkingTokens = block.thinking_tokens
  if (!text && !reasoning && !thinkingTokens) return null
  return {
    messageId: block.message_id,
    text,
    reasoning,
    reasoningPreview: reasoning ? thinkingPreview(reasoning, true) : '',
    thinkingTokens,
  }
}

function hasVisibleContent(m: TimelineMessage): boolean {
  return (
    isTurnInput(m) ||
    !!m.text.trim() ||
    !!m.reasoning ||
    !!m.reasoningDeferred ||
    !!m.contentDeferred ||
    (m.failureReason !== 'quota_paused' && NOTABLE_STATUS.has(m.status ?? '')) ||
    modelMismatch(m.selectedModel, m.actualModel)
  )
}

function settleToolData(tool: ToolData, settled: boolean, inBackground: boolean): ToolData {
  if (!isToolRunning(tool)) return tool
  if (inBackground) return tool.background === true ? tool : { ...tool, background: true }
  return settled && tool.background !== true ? { ...tool, state: 'interrupted' } : tool
}

function buildToolViewModel(
  callId: string,
  rawTool: ToolData | undefined,
  settled: boolean,
  inBackground: boolean,
): ToolViewModel {
  const base: ToolData = rawTool ?? {
    call_id: callId,
    name: 'tool',
    state: settled ? 'interrupted' : 'running',
  }
  const tool = settleToolData(base, settled, inBackground)
  const name = typeof tool.name === 'string' && tool.name ? tool.name : 'tool'
  const state = String(tool.state ?? 'running')
  const display = formatToolDisplay(tool.display, name)
  const formattedOutput =
    display ??
    (tool.output !== undefined && tool.output !== null ? formatToolOutput(tool.output, name) : null)
  const errorText =
    typeof tool.error === 'string' && tool.error.trim()
      ? tool.error.trim()
      : tool.error && typeof tool.error === 'object'
        ? JSON.stringify(tool.error, null, 2)
        : null
  const replay = tool.replayContent as { sessionId?: unknown; seq?: unknown } | undefined
  const replayContent =
    replay && typeof replay.sessionId === 'string' && typeof replay.seq === 'string'
      ? { sessionId: replay.sessionId, seq: replay.seq }
      : undefined

  return {
    callId,
    name,
    displayName: toolDisplayName(name),
    verb: toolVerb(name),
    state,
    stateLabel: toolStateLabel(state),
    mark: timelineMark(tool),
    running: isToolRunning(tool),
    failed: isToolFailed(tool),
    inBackground: inBackground || tool.background === true,
    rationale: cleanRationale(tool.rationale ?? tool.command_summary ?? tool.task_summary ?? ''),
    runCodeHint: runCodeHint(tool),
    formattedOutput,
    errorText,
    durationMs: typeof tool.duration_ms === 'number' ? tool.duration_ms : undefined,
    startedAtMs: typeof tool.started_at_ms === 'number' ? tool.started_at_ms : undefined,
    replayContent,
    raw: tool,
  }
}

function buildToolFromCallEvents(
  callId: string,
  callEvents: DurableEvent[] | undefined,
  projection: SessionTimelineProjection,
  activeRunId: string | null,
): ToolViewModel {
  const settled = callRunEnded(projection.callRuns, callId, activeRunId)
  const inBg = callInBackground(projection.backgroundCalls, callId)
  const map = callEvents && callEvents.length > 0 ? toolCalls(callEvents) : undefined
  const raw = map?.get(callId) ?? map?.values().next().value
  return buildToolViewModel(callId, raw, settled, inBg)
}

interface CachedSettledTurn {
  readonly eventLength: number
  readonly model: string | undefined
  readonly leadingCount: number
  readonly tailCount: number
  readonly nextTryMs: number | undefined
  readonly truncationRunId: string | undefined
  readonly usage: TurnUsageSummary | undefined
  readonly quota: readonly string[] | undefined
  readonly footerMessage: TimelineMessage | undefined
  readonly liveTailMessageId: string | undefined
  readonly liveTailTextOffset: number
  readonly liveTailReasoningOffset: number
  readonly row: TimelineTurnRow
}

const settledTurnCache = new WeakMap<DurableEvent[], CachedSettledTurn>()

function sameStringListShallow(
  a: readonly string[] | undefined,
  b: readonly string[] | undefined,
): boolean {
  if (a === b) return true
  if (!a || !b || a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false
  return true
}

interface TurnSegmentCtx {
  readonly anchorId: string
  readonly running: boolean
  readonly projection: SessionTimelineProjection
  readonly activeRunId: string | null
  readonly now: number
  readonly partsByCall: ReadonlyMap<string, DurableEvent[]>
  readonly liveGroupKeys: Map<string, string>
  readonly reasoningFoldKey: (messageId: string, partKey: string) => string
}

function mapGroupSegment(
  seg: Extract<FlowSegment, { kind: 'group' }>,
  isStreamingSeg: boolean,
  ctx: TurnSegmentCtx,
): TimelineGroupSegment {
  const callIds = seg.items.flatMap((item) => (item.kind === 'tool' ? [item.callId] : []))
  const foldKey = resolveGroupFoldKey(callIds, ctx.liveGroupKeys)
  const tools: ToolViewModel[] = []
  const items: TimelineGroupChildSegment[] = seg.items.map((child): TimelineGroupChildSegment => {
    if (child.kind === 'tool') {
      const vm = buildToolFromCallEvents(
        child.callId,
        ctx.partsByCall.get(child.callId),
        ctx.projection,
        ctx.activeRunId,
      )
      tools.push(vm)
      return {
        kind: 'tool',
        key: `part:${child.key}`,
        foldKey: `tool:${child.callId}`,
        callId: child.callId,
        tool: vm,
      }
    }
    const childFold = ctx.reasoningFoldKey(child.messageId, child.key)
    return {
      kind: 'reasoning',
      key: childFold,
      foldKey: childFold,
      messageId: child.messageId,
      text: child.text,
      preview: thinkingPreview(child.text, false),
      blocks: thinkingBlocks(child.text),
      streaming: false,
    }
  })
  const runningCount = tools.filter((vm) => vm.running).length
  const failedCount = tools.filter((vm) => vm.failed).length
  return {
    kind: 'group',
    key: foldKey,
    foldKey,
    callId: seg.callId,
    items,
    tools,
    timeline: groupTimeline(
      tools.map((vm) => vm.raw),
      ctx.now,
    ),
    runningCount,
    failedCount,
    totalCount: tools.length,
    streaming: isStreamingSeg,
  }
}

function mapFlowSegment(
  seg: FlowSegment,
  isStreamingSeg: boolean,
  ctx: TurnSegmentCtx,
): TimelineTurnSegment {
  if (seg.kind === 'reasoning') {
    const foldKey = ctx.reasoningFoldKey(seg.messageId, seg.key)
    return {
      kind: 'reasoning',
      key: foldKey,
      foldKey,
      messageId: seg.messageId,
      text: seg.text,
      preview: thinkingPreview(seg.text, isStreamingSeg),
      blocks: thinkingBlocks(seg.text),
      streaming: isStreamingSeg,
    }
  }
  if (seg.kind === 'text') {
    return {
      kind: 'text',
      key: `part:${seg.key}`,
      messageId: seg.messageId,
      text: seg.text,
      streaming: isStreamingSeg,
    }
  }
  if (seg.kind === 'tool') {
    return {
      kind: 'tool',
      key: `part:${seg.key}`,
      foldKey: `tool:${seg.callId}`,
      callId: seg.callId,
      tool: buildToolFromCallEvents(
        seg.callId,
        ctx.partsByCall.get(seg.callId),
        ctx.projection,
        ctx.activeRunId,
      ),
    }
  }
  if (seg.kind === 'message') {
    return {
      kind: 'message',
      key: `message:${seg.callId}`,
      callId: seg.callId,
      tool: buildToolFromCallEvents(
        seg.callId,
        ctx.partsByCall.get(seg.callId),
        ctx.projection,
        ctx.activeRunId,
      ),
    }
  }
  if (seg.kind === 'report') {
    return {
      kind: 'report',
      key: `report:${seg.callId}`,
      callId: seg.callId,
      text: seg.text,
      images: seg.images,
    }
  }
  if (seg.kind === 'window') {
    return {
      kind: 'window',
      key: `window:${seg.key}`,
      epochId: seg.epochId,
      detail: seg.detail,
    }
  }
  return mapGroupSegment(seg, isStreamingSeg, ctx)
}

function buildTurnSegments(
  anchorId: string,
  anchorEvents: DurableEvent[],
  running: boolean,
  projection: SessionTimelineProjection,
  activeRunId: string | null,
  now: number,
  isFoldOpen?: (key: string) => boolean,
): {
  hasReply: boolean
  preparation: readonly ToolViewModel[]
  segments: readonly TimelineTurnSegment[]
  lastFlowSegment: FlowSegment | undefined
} {
  const parts = turnParts(anchorEvents)
  const preparation =
    parts.preparation.length > 0
      ? [...toolCalls(parts.preparation).entries()].map(([id, raw]) =>
          buildToolViewModel(id, raw, !running, false),
        )
      : []

  if (!parts.hasReply) {
    const rest = anchorEvents.filter((e) => !isPreparation(e.type))
    const segments: TimelineTurnSegment[] = []
    for (const e of rest) {
      if (isWindowSwitch(e)) {
        segments.push({
          kind: 'window',
          key: `window:${e.seq}`,
          epochId: typeof e.data?.epoch_id === 'string' ? e.data.epoch_id : undefined,
          detail: windowSwitchDetail(e, anchorEvents),
        })
      }
    }
    const calls = toolCalls(rest)
    for (const [callId, raw] of calls.entries()) {
      const settled = !running || callRunEnded(projection.callRuns, callId, activeRunId)
      const inBg = callInBackground(projection.backgroundCalls, callId)
      segments.push({
        kind: 'tool',
        key: `tool:${callId}`,
        foldKey: `tool:${callId}`,
        callId,
        tool: buildToolViewModel(callId, raw, settled, inBg),
      })
    }
    return { hasReply: false, preparation, segments, lastFlowSegment: undefined }
  }

  const reasoningKeysByMsg = new Map<string, Map<string, number>>()
  const reasoningFoldKey = (messageId: string, partKey: string): string => {
    if (!messageId) return `part:${partKey}`
    let keys = reasoningKeysByMsg.get(messageId)
    if (!keys) {
      keys = new Map()
      reasoningKeysByMsg.set(messageId, keys)
    }
    let ordinal = keys.get(partKey)
    if (ordinal === undefined) {
      ordinal = keys.size
      keys.set(partKey, ordinal)
    }
    return reasoningSegmentKey(messageId, ordinal)
  }
  const stepFoldKey = (step: GroupChildSegment): string =>
    step.kind === 'tool' ? `tool:${step.callId}` : reasoningFoldKey(step.messageId, step.key)

  const flow = turnFlow(anchorEvents, {
    liveTail: running,
    ...(isFoldOpen
      ? { isPinnedOutside: (step: GroupChildSegment) => isFoldOpen(stepFoldKey(step)) }
      : {}),
  })

  const segCtx: TurnSegmentCtx = {
    anchorId,
    running,
    projection,
    activeRunId,
    now,
    partsByCall: parts.byCall,
    liveGroupKeys: new Map<string, string>(),
    reasoningFoldKey,
  }
  const segments: TimelineTurnSegment[] = flow.map((seg, idx) =>
    mapFlowSegment(seg, running && idx === flow.length - 1, segCtx),
  )

  return {
    hasReply: true,
    preparation,
    segments,
    lastFlowSegment: flow.at(-1),
  }
}

interface LiveTailEntry {
  readonly messageId: string
  readonly text: number
  readonly reasoning: number
  readonly textStep?: unknown
  readonly step?: unknown
}

interface TimelineBuildContext {
  readonly input: BuildTimelineRowsInput
  readonly projection: SessionTimelineProjection
  readonly owners: Map<string, string>
  readonly footerByOwner: Map<string, TimelineMessage>
  readonly shownReasons: Map<string, Set<string>>
  readonly activeRunId: string | null
  readonly runningAnchor: string | undefined
  readonly lastNonQueuedInput: string | undefined
  readonly lastShownInputId: string | undefined
  readonly lastTruncation: TruncationInfo | null
  readonly quotas: Map<string, string[]>
  readonly pinnedSet: Set<string>
  readonly foldedSet: Set<string>
  readonly liveTailByAnchor: Map<string, LiveTailEntry>
  readonly lastLegacyAnswerByRun: Map<string, string>
  readonly now: number
}

function mapMessageOwners(
  ordered: readonly TimelineMessage[],
  byId: ReadonlyMap<string, TimelineMessage>,
  projection: SessionTimelineProjection,
): Map<string, string> {
  const owners = new Map<string, string>()
  let currentOwner = ''
  for (const m of ordered) {
    if (isTurnInput(m)) {
      currentOwner = m.message_id
      continue
    }
    const owner = (m.run_id ? projection.runOwners.get(m.run_id) : undefined) ?? currentOwner
    if (owner && byId.has(owner)) owners.set(m.message_id, owner)
  }
  return owners
}

function collectFootersByOwner(
  ordered: readonly TimelineMessage[],
  owners: ReadonlyMap<string, string>,
  projection: SessionTimelineProjection,
): Map<string, TimelineMessage> {
  const footerByOwner = new Map<string, TimelineMessage>()
  for (const m of ordered) {
    const owner = owners.get(m.message_id)
    if (owner && projection.partTurns.has(owner) && m.role === 'assistant') {
      footerByOwner.set(owner, m)
    }
  }
  return footerByOwner
}

function collectShownReasons(
  ordered: readonly TimelineMessage[],
  owners: ReadonlyMap<string, string>,
): Map<string, Set<string>> {
  const shownReasons = new Map<string, Set<string>>()
  for (const m of ordered) {
    if ((m.status !== 'failed' && m.status !== 'uncertain' && m.status !== 'partial') || !m.failureReason) continue
    const owner = isTurnInput(m) ? m.message_id : owners.get(m.message_id)
    if (!owner) continue
    const set = shownReasons.get(owner) ?? new Set<string>()
    set.add(m.failureReason)
    shownReasons.set(owner, set)
  }
  return shownReasons
}

function filterUnseenNotices(
  shownReasons: ReadonlyMap<string, Set<string>>,
  anchorId: string,
  list: string[] | undefined,
): readonly string[] {
  if (!list || list.length === 0) return EMPTY_STRINGS
  const shown = shownReasons.get(anchorId)
  if (!shown) return list
  const filtered = list.filter((notice) => !shown.has(notice))
  return filtered.length ? filtered : EMPTY_STRINGS
}

function findLastInputId(
  ordered: readonly TimelineMessage[],
  predicate: (m: TimelineMessage) => boolean,
): string | undefined {
  for (let i = ordered.length - 1; i >= 0; i--) {
    if (predicate(ordered[i])) return ordered[i].message_id
  }
  return undefined
}

interface CachedMessageIndex {
  readonly dismissedSize: number
  readonly waitingSize: number
  readonly partTurnsSize: number
  readonly runOwnersSize: number
  readonly ordered: readonly TimelineMessage[]
  readonly owners: Map<string, string>
  readonly footerByOwner: Map<string, TimelineMessage>
  readonly shownReasons: Map<string, Set<string>>
  readonly lastNonQueuedInput: string | undefined
  readonly lastShownInputId: string | undefined
  readonly lastLegacyAnswerByRun: Map<string, string>
}

interface CachedTruncationScan {
  len: number
  info: TruncationInfo | null
}

interface CachedRowsSnapshot {
  readonly messages: readonly TimelineMessage[]
  readonly pinnedItems: readonly PinnedItem[] | undefined
  readonly foldedMessageIds: readonly string[] | undefined
  readonly activeRunId: string | null
  readonly runningAnchor: string | undefined
  readonly lastTurnAnchorId: string | undefined
  readonly lastTurnRowIndex: number
  readonly standaloneLiveCount: number
  readonly showTurnQuota: boolean
  readonly turnQuotaReadings: TurnQuotaReadings | undefined
  readonly lastTruncation: TruncationInfo | null
  readonly rows: readonly TimelineRow[]
}

const EMPTY_LIVE_TAILS = new Map<string, LiveTailEntry>()
const EMPTY_STRING_SET = new Set<string>()
const EMPTY_QUOTA_MAP = new Map<string, string[]>()
const messageIndexCache = new WeakMap<readonly TimelineMessage[], CachedMessageIndex>()
const truncationScanCache = new WeakMap<readonly DurableEvent[], CachedTruncationScan>()
const rowsSnapshotCache = new WeakMap<readonly DurableEvent[], CachedRowsSnapshot>()

function getOrComputeTruncation(events: readonly DurableEvent[]): TruncationInfo | null {
  const cached = truncationScanCache.get(events)
  if (cached && cached.len <= events.length) {
    for (let i = cached.len; i < events.length; i += 1) {
      const e = events[i]
      if (e.type !== 'run.finished') continue
      const reason =
        typeof e.data?.truncation === 'string' && e.data.truncation
          ? e.data.truncation
          : e.data?.reason === 'truncated'
            ? 'truncated'
            : null
      cached.info = reason ? { runId: e.run_id ?? String(e.data?.run_id ?? ''), reason } : null
    }
    cached.len = events.length
    return cached.info
  }
  const info = turnTruncation(events)
  truncationScanCache.set(events, { len: events.length, info })
  return info
}

function getOrBuildMessageIndex(
  messages: readonly TimelineMessage[],
  projection: SessionTimelineProjection,
): CachedMessageIndex {
  const dismissedSize = projection.dismissedQuotaMessages.size
  const waitingSize = projection.order.waiting.size
  const partTurnsSize = projection.partTurns.size
  const runOwnersSize = projection.runOwners.size
  const cached = messageIndexCache.get(messages)
  if (
    cached &&
    cached.dismissedSize === dismissedSize &&
    cached.waitingSize === waitingSize &&
    cached.partTurnsSize === partTurnsSize &&
    cached.runOwnersSize === runOwnersSize
  ) {
    return cached
  }

  const visibleMessages = dismissedSize
    ? messages.filter(
        (m) =>
          m.role !== 'system_notification' || !projection.dismissedQuotaMessages.has(m.message_id),
      )
    : messages
  const ordered = orderMessages([...visibleMessages], projection.order)
  const byId = new Map<string, TimelineMessage>(ordered.map((m) => [m.message_id, m]))
  const owners = mapMessageOwners(ordered, byId, projection)
  const next: CachedMessageIndex = {
    dismissedSize,
    waitingSize,
    partTurnsSize,
    runOwnersSize,
    ordered,
    owners,
    footerByOwner: collectFootersByOwner(ordered, owners, projection),
    shownReasons: collectShownReasons(ordered, owners),
    lastNonQueuedInput: findLastInputId(
      ordered,
      (m) => isTurnInput(m) && !projection.inputDelivery.has(m.message_id),
    ),
    lastShownInputId: findLastInputId(ordered, isTurnInput),
    lastLegacyAnswerByRun: collectLastLegacyAnswerByRun(ordered, owners, projection),
  }
  messageIndexCache.set(messages, next)
  return next
}

function indexLiveTails(
  projection: SessionTimelineProjection,
  activeRunId: string | null,
  hasLiveBlocks: boolean,
): Map<string, LiveTailEntry> {
  if (!activeRunId && !hasLiveBlocks) return EMPTY_LIVE_TAILS
  if (projection.partOffsets.size === 0) return EMPTY_LIVE_TAILS
  const map = new Map<string, LiveTailEntry>()
  for (const [messageId, offset] of projection.partOffsets.entries()) {
    if (!offset.anchor) continue
    map.set(offset.anchor, {
      messageId,
      text: offset.text,
      reasoning: offset.reasoning,
      textStep: offset.textStep,
      step: offset.step,
    })
  }
  return map
}

function collectLastLegacyAnswerByRun(
  ordered: readonly TimelineMessage[],
  owners: ReadonlyMap<string, string>,
  projection: SessionTimelineProjection,
): Map<string, string> {
  const map = new Map<string, string>()
  for (const m of ordered) {
    const owner = owners.get(m.message_id)
    if (owner && projection.partTurns.has(owner)) continue
    if (m.role === 'assistant' && m.run_id && hasVisibleContent(m)) {
      map.set(m.run_id, m.message_id)
    }
  }
  return map
}

function isAnchorRunning(ctx: TimelineBuildContext, anchorId: string): boolean {
  if (!ctx.activeRunId) return false
  if (ctx.runningAnchor) return ctx.runningAnchor === anchorId
  const runs = ctx.projection.runIdsByUserTurn
  return (
    runs.get(anchorId) === ctx.activeRunId ||
    (runs.size === 0 && ctx.lastNonQueuedInput === anchorId)
  )
}

interface TurnCacheMatchInput {
  readonly eventLength: number
  readonly model: string | undefined
  readonly leadingCount: number
  readonly tailCount: number
  readonly nextTryMs: number | undefined
  readonly truncationRunId: string | undefined
  readonly usage: TurnUsageSummary | undefined
  readonly quota: readonly string[] | undefined
  readonly footerMessage: TimelineMessage | undefined
  readonly liveTail: LiveTailEntry | undefined
}

function matchesCachedTurn(cached: CachedSettledTurn, cur: TurnCacheMatchInput): boolean {
  return (
    cached.eventLength === cur.eventLength &&
    cached.model === cur.model &&
    cached.leadingCount === cur.leadingCount &&
    cached.tailCount === cur.tailCount &&
    cached.nextTryMs === cur.nextTryMs &&
    cached.truncationRunId === cur.truncationRunId &&
    cached.usage === cur.usage &&
    sameStringListShallow(cached.quota, cur.quota) &&
    cached.footerMessage === cur.footerMessage &&
    cached.liveTailMessageId === cur.liveTail?.messageId &&
    cached.liveTailTextOffset === (cur.liveTail?.text ?? -1) &&
    cached.liveTailReasoningOffset === (cur.liveTail?.reasoning ?? -1)
  )
}

function buildLiveTailOffsets(
  liveTail: LiveTailEntry | undefined,
  lastSeg: FlowSegment | undefined,
): LiveTailOffsets | undefined {
  if (!liveTail) return undefined
  const lastSegMessageId =
    lastSeg && (lastSeg.kind === 'text' || lastSeg.kind === 'reasoning')
      ? lastSeg.messageId
      : undefined
  return {
    text: liveTail.text,
    reasoning: liveTail.reasoning,
    textStep: liveTail.textStep,
    step: liveTail.step,
    lastSegmentKind: lastSeg?.kind,
    lastSegmentMessageId: lastSegMessageId,
  }
}

function buildTurnRowForAnchor(
  ctx: TimelineBuildContext,
  anchorId: string,
): TimelineTurnRow | null {
  const { projection } = ctx
  const anchorEvents = projection.byAnchor.get(anchorId) ?? EMPTY_EVENTS
  const running = isAnchorRunning(ctx, anchorId)
  const leadingNotices = filterUnseenNotices(
    ctx.shownReasons,
    anchorId,
    projection.leadingNoticesByAnchor.get(anchorId),
  )
  const tailNotices = filterUnseenNotices(
    ctx.shownReasons,
    anchorId,
    projection.tailNoticesByAnchor.get(anchorId),
  )
  const nextTryMs = projection.nextTry?.anchor === anchorId ? projection.nextTry.atMs : undefined
  const runId = projection.runIdsByUserTurn.get(anchorId)
  const truncation =
    ctx.lastTruncation && ctx.lastShownInputId === anchorId && runId === ctx.lastTruncation.runId
      ? ctx.lastTruncation
      : null
  const footerMessage = ctx.footerByOwner.get(anchorId)
  const allowRunMetrics = Boolean(runId && (footerMessage || !ctx.lastLegacyAnswerByRun.has(runId)))
  const usage = allowRunMetrics && runId ? projection.turnUsages.get(runId) : undefined
  const quota = allowRunMetrics && runId ? ctx.quotas.get(runId) : undefined
  const liveTail = ctx.liveTailByAnchor.get(anchorId)
  const model = projection.modelByAnchor.get(anchorId)

  const hasAny =
    anchorEvents.length > 0 ||
    leadingNotices.length > 0 ||
    tailNotices.length > 0 ||
    nextTryMs !== undefined ||
    truncation !== null ||
    liveTail !== undefined ||
    footerMessage !== undefined ||
    usage !== undefined ||
    Boolean(quota?.length)
  if (!hasAny) return null

  const cacheKey: TurnCacheMatchInput = {
    eventLength: anchorEvents.length,
    model,
    leadingCount: leadingNotices.length,
    tailCount: tailNotices.length,
    nextTryMs,
    truncationRunId: truncation?.runId,
    usage,
    quota,
    footerMessage,
    liveTail,
  }
  const canUseSettledCache = !running && !ctx.input.isFoldOpen && anchorEvents.length > 0
  const cached = canUseSettledCache ? settledTurnCache.get(anchorEvents) : undefined
  if (cached && matchesCachedTurn(cached, cacheKey)) return cached.row

  const built = buildTurnSegments(
    anchorId,
    anchorEvents,
    running,
    projection,
    ctx.activeRunId,
    ctx.now,
    ctx.input.isFoldOpen,
  )
  const turnRow: TimelineTurnRow = {
    kind: 'turn',
    id: `turn:${anchorId}`,
    anchorId,
    running,
    model,
    hasReply: built.hasReply,
    preparation: built.preparation,
    segments: built.segments,
    leadingNotices,
    tailNotices,
    nextTryMs,
    truncation,
    usage,
    quota,
    runId,
    footerMessage,
    liveTailMessageId: liveTail?.messageId,
    liveTailOffsets: buildLiveTailOffsets(liveTail, built.lastFlowSegment),
  }
  if (canUseSettledCache) {
    settledTurnCache.set(anchorEvents, {
      eventLength: anchorEvents.length,
      model,
      leadingCount: leadingNotices.length,
      tailCount: tailNotices.length,
      nextTryMs,
      truncationRunId: truncation?.runId,
      usage,
      quota,
      footerMessage,
      liveTailMessageId: liveTail?.messageId,
      liveTailTextOffset: liveTail?.text ?? -1,
      liveTailReasoningOffset: liveTail?.reasoning ?? -1,
      row: turnRow,
    })
  }
  return turnRow
}

function buildAssistantRowForMessage(
  ctx: TimelineBuildContext,
  m: TimelineMessage,
): TimelineAssistantRow {
  const squash = squashInfo(m)
  const runEnded =
    m.role === 'assistant' && m.run_id && ctx.lastLegacyAnswerByRun.get(m.run_id) === m.message_id
      ? m.run_id
      : undefined
  return {
    kind: 'assistant',
    id: `assistant:${m.message_id}`,
    messageId: m.message_id,
    message: m,
    cleanText: stripNotes(m.text),
    squash,
    squashText: squash ? squashLabel(squash) : undefined,
    reasoningBlocks: m.reasoning ? thinkingBlocks(m.reasoning) : [],
    reasoningPreview: m.reasoning ? thinkingPreview(m.reasoning, false) : '',
    pinned: ctx.pinnedSet.has(m.message_id),
    folded: ctx.foldedSet.has(m.message_id),
    hasModelMismatch: modelMismatch(m.selectedModel, m.actualModel),
    runId: runEnded,
    usage: runEnded ? ctx.projection.turnUsages.get(runEnded) : undefined,
    quota: runEnded ? ctx.quotas.get(runEnded) : undefined,
  }
}

function buildTurnInputRow(
  m: TimelineMessage,
  turnNumber: number,
  queued: boolean,
  ctx: TimelineBuildContext,
): TimelineUserRow | TimelineNotificationRow {
  if (m.role === 'system_notification') {
    return {
      kind: 'notification',
      id: `notification:${m.message_id}`,
      messageId: m.message_id,
      message: m,
      notification: m.notification,
      queued,
    }
  }
  return {
    kind: 'user',
    id: `user:${m.message_id}`,
    messageId: m.message_id,
    message: m,
    turnNumber,
    queued,
    delivery: ctx.projection.inputDelivery.get(m.message_id),
    pinned: ctx.pinnedSet.has(m.message_id),
    folded: ctx.foldedSet.has(m.message_id),
  }
}

function projectOrderedRows(
  ordered: readonly TimelineMessage[],
  standaloneLiveIds: readonly string[],
  ctx: TimelineBuildContext,
): TimelineRow[] {
  const { projection, owners, input } = ctx
  let standaloneInserted = false
  const rows: TimelineRow[] = []
  let userTurnCount = 0

  const insertStandaloneLiveRows = (): void => {
    if (standaloneInserted) return
    standaloneInserted = true
    for (const msgId of standaloneLiveIds) {
      rows.push({ kind: 'live', id: `live:${msgId}`, sessionId: input.sessionId, messageId: msgId })
    }
  }

  for (const m of ordered) {
    if (!standaloneInserted && projection.order.waiting.has(m.message_id)) {
      insertStandaloneLiveRows()
    }
    if (isTurnInput(m)) {
      const queued = projection.order.waiting.has(m.message_id)
      if (m.role !== 'system_notification') userTurnCount += 1
      rows.push(buildTurnInputRow(m, userTurnCount, queued, ctx))
      const turnRow = buildTurnRowForAnchor(ctx, m.message_id)
      if (turnRow) rows.push(turnRow)
      continue
    }

    const owner = owners.get(m.message_id)
    if (owner && projection.partTurns.has(owner)) continue
    if (!hasVisibleContent(m)) continue
    rows.push(buildAssistantRowForMessage(ctx, m))
  }

  insertStandaloneLiveRows()
  return rows
}

/**
 * Pure projection from settled session state to flat `TimelineRow[]` ready for virtualized timeline rendering.
 * Streaming token deltas never need to call this: turn rows expose `liveTailMessageId` + `liveTailOffsets`,
 * and pre-part streams emit `live` rows keyed by `messageId`, so cells subscribe directly to `store.liveBlock`.
 */
function findLiveTailForAnchor(
  projection: SessionTimelineProjection,
  anchorId: string,
): Map<string, LiveTailEntry> {
  if (projection.partOffsets.size === 0) return EMPTY_LIVE_TAILS
  // Find the latest part message belonging to `anchorId` directly from its own events (O(turn_len) instead of O(all_turns)).
  const anchorEvents = projection.byAnchor.get(anchorId)
  if (!anchorEvents || anchorEvents.length === 0) return EMPTY_LIVE_TAILS
  for (let i = anchorEvents.length - 1; i >= 0; i -= 1) {
    const e = anchorEvents[i]
    if (e.type !== 'message.part') continue
    const msgId = typeof e.data?.message_id === 'string' ? e.data.message_id : ''
    if (!msgId) continue
    const offset = projection.partOffsets.get(msgId)
    if (!offset || offset.anchor !== anchorId) continue
    const single = new Map<string, LiveTailEntry>()
    single.set(anchorId, {
      messageId: msgId,
      text: offset.text,
      reasoning: offset.reasoning,
      textStep: offset.textStep,
      step: offset.step,
    })
    return single
  }
  return EMPTY_LIVE_TAILS
}

function matchesFastTailSnap(
  prevSnap: CachedRowsSnapshot | undefined,
  input: BuildTimelineRowsInput,
  runningAnchor: string | undefined,
  standaloneLiveCount: number,
  showTurnQuota: boolean,
  lastTruncation: TruncationInfo | null,
): prevSnap is CachedRowsSnapshot {
  if (!prevSnap || input.isFoldOpen || input.activeRunId === null || !runningAnchor) return false
  return (
    prevSnap.activeRunId === input.activeRunId &&
    prevSnap.runningAnchor === runningAnchor &&
    prevSnap.lastTurnAnchorId === runningAnchor &&
    prevSnap.messages === input.messages &&
    prevSnap.pinnedItems === input.pinnedItems &&
    prevSnap.foldedMessageIds === input.foldedMessageIds &&
    prevSnap.standaloneLiveCount === 0 &&
    standaloneLiveCount === 0 &&
    prevSnap.showTurnQuota === showTurnQuota &&
    prevSnap.turnQuotaReadings === input.turnQuotaReadings &&
    prevSnap.lastTruncation === lastTruncation
  )
}

function buildPinnedSet(pinnedItems: readonly PinnedItem[] | undefined): Set<string> {
  if (!pinnedItems || pinnedItems.length === 0) return EMPTY_STRING_SET
  const set = new Set<string>()
  for (const p of pinnedItems) {
    if (p.target_kind === 'message' && p.pinned) set.add(p.target_id)
  }
  return set
}

export function buildTimelineRows(input: BuildTimelineRowsInput): TimelineModelSnapshot {
  const events = input.events
  const projection = getSessionTimelineProjection(events)
  const msgIndex = getOrBuildMessageIndex(input.messages, projection)
  const activeRunId = input.activeRunId
  const runningAnchor = activeRunId ? projection.runningAnchorByRun.get(activeRunId) : undefined
  const lastTruncation = getOrComputeTruncation(events)
  const showTurnQuota = input.showTurnQuota !== false
  const hasLiveBlocks = (input.liveBlockIds?.length ?? 0) > 0
  const standaloneLiveIds = hasLiveBlocks
    ? (input.liveBlockIds ?? []).filter(
        (msgId) => !projection.partMessageIds.has(msgId) && !msgIndex.owners.has(msgId),
      )
    : EMPTY_STRINGS

  // A single new assistant stream belongs to the running turn even before its
  // first durable part. Keep its row anchored to the user turn instead of
  // swapping a standalone virtual row in/out at the first commit.
  const pendingAnchor = activeRunId
    ? runningAnchor ?? [...projection.runIdsByUserTurn].find(([, id]) => id === activeRunId)?.[0]
    : undefined
  const pendingId = pendingAnchor && standaloneLiveIds.length === 1 ? standaloneLiveIds[0] : undefined
  const prevSnap = rowsSnapshotCache.get(events)
  const canFastTailRebuild = matchesFastTailSnap(
    prevSnap,
    input,
    runningAnchor,
    standaloneLiveIds.length,
    showTurnQuota,
    lastTruncation,
  )

  const baseLiveTails =
    canFastTailRebuild && runningAnchor
      ? findLiveTailForAnchor(projection, runningAnchor)
      : indexLiveTails(projection, activeRunId, hasLiveBlocks)
  const liveTailByAnchor = pendingAnchor && pendingId
    ? new Map([...baseLiveTails, [pendingAnchor, { messageId: pendingId, text: 0, reasoning: 0 }] as const])
    : baseLiveTails

  const ctx: TimelineBuildContext = {
    input,
    projection,
    owners: msgIndex.owners,
    footerByOwner: msgIndex.footerByOwner,
    shownReasons: msgIndex.shownReasons,
    activeRunId,
    runningAnchor,
    lastNonQueuedInput: msgIndex.lastNonQueuedInput,
    lastShownInputId: msgIndex.lastShownInputId,
    lastTruncation,
    quotas: showTurnQuota
      ? turnQuotaByRun(events as DurableEvent[], input.turnQuotaReadings)
      : EMPTY_QUOTA_MAP,
    pinnedSet: buildPinnedSet(input.pinnedItems),
    foldedSet:
      input.foldedMessageIds && input.foldedMessageIds.length > 0
        ? new Set(input.foldedMessageIds)
        : EMPTY_STRING_SET,
    liveTailByAnchor,
    lastLegacyAnswerByRun: msgIndex.lastLegacyAnswerByRun,
    now: input.now ?? Date.now(),
  }

  let rows: TimelineRow[]
  if (canFastTailRebuild && prevSnap && runningAnchor) {
    const updatedTail = buildTurnRowForAnchor(ctx, runningAnchor)
    rows = prevSnap.rows.slice(0, prevSnap.lastTurnRowIndex)
    if (updatedTail) rows.push(updatedTail)
  } else {
    rows = projectOrderedRows(msgIndex.ordered, pendingId ? EMPTY_STRINGS : standaloneLiveIds, ctx)
  }

  const lastRow = rows[rows.length - 1]
  rowsSnapshotCache.set(events, {
    messages: input.messages,
    pinnedItems: input.pinnedItems,
    foldedMessageIds: input.foldedMessageIds,
    activeRunId,
    runningAnchor,
    lastTurnAnchorId: lastRow?.kind === 'turn' ? lastRow.anchorId : undefined,
    lastTurnRowIndex: lastRow?.kind === 'turn' ? rows.length - 1 : rows.length,
    standaloneLiveCount: standaloneLiveIds.length,
    showTurnQuota,
    turnQuotaReadings: input.turnQuotaReadings,
    lastTruncation,
    rows,
  })

  const sessionNotices = projection.pendingAutoHandoffNotice
    ? [...projection.orphanNotices, projection.pendingAutoHandoffNotice]
    : projection.orphanNotices

  return {
    rows,
    projection,
    sessionNotices,
    activeTurnId: activeRunId ? (ctx.runningAnchor ?? ctx.lastNonQueuedInput) : undefined,
  }
}

/** Convenience wrapper for raw `SessionView` snapshots (useful in tests & non-reactive callers). */
export function buildTimelineRowsFromSession(
  session: SessionView,
  options?: {
    now?: number
    showTurnQuota?: boolean
    turnQuotaReadings?: TurnQuotaReadings
    isFoldOpen?: (key: string) => boolean
  },
): TimelineModelSnapshot {
  return buildTimelineRows({
    sessionId: session.session_id,
    events: session.events,
    messages: session.messages,
    activeRunId: session.activeRunId,
    liveBlockIds: Object.keys(session.liveBlocks),
    pinnedItems: session.pinnedItems,
    foldedMessageIds: session.foldedMessageIds,
    now: options?.now,
    showTurnQuota: options?.showTurnQuota,
    turnQuotaReadings: options?.turnQuotaReadings,
    isFoldOpen: options?.isFoldOpen,
  })
}

export interface ReactiveTimelineModel {
  readonly snapshot: Accessor<TimelineModelSnapshot>
  readonly rows: Accessor<readonly TimelineRow[]>
  readonly projection: Accessor<SessionTimelineProjection>
  readonly sessionNotices: Accessor<readonly string[]>
  readonly activeTurnId: Accessor<string | undefined>
}

export interface CreateTimelineModelOptions {
  readonly isFoldOpen?: (key: string) => boolean
  readonly now?: Accessor<number>
  readonly showTurnQuota?: Accessor<boolean>
  readonly turnQuotaReadings?: Accessor<TurnQuotaReadings | undefined>
}

/**
 * Reactive SolidJS `createMemo()` timeline projection from `SessionSignals`.
 * Reads ONLY settled session signals (`eventsVersion`, `messages`, `activeRunId`, `liveBlockIds`, `pinnedItems`,
 * `foldedMessageIds`), so streaming token deltas in `liveBlock(msgId)` fire 0 row rebuilds.
 */
export function createTimelineModel(
  session: SessionSignals,
  options: CreateTimelineModelOptions = {},
): ReactiveTimelineModel {
  const activeRunId = createMemo(() => session.meta().activeRunId)
  const projectionMemo = createMemo(() =>
    getSessionTimelineProjection(session.eventsVersion().list),
  )
  // Only re-trigger row projection when a streaming message lacks durable parts (standalone `live` row).
  const standaloneLiveIds = createMemo(
    () => {
      const partIds = projectionMemo().partMessageIds
      return session.liveBlockIds().filter((id) => !partIds.has(id))
    },
    undefined,
    { equals: sameStringListShallow },
  )

  const snapshot = createMemo<TimelineModelSnapshot>(() => {
    const { list } = session.eventsVersion()
    return buildTimelineRows({
      sessionId: session.sessionId,
      events: list,
      messages: session.messages(),
      activeRunId: activeRunId(),
      liveBlockIds: standaloneLiveIds(),
      pinnedItems: session.pinnedItems(),
      foldedMessageIds: session.foldedMessageIds(),
      now: options.now ? options.now() : undefined,
      showTurnQuota: options.showTurnQuota ? options.showTurnQuota() : true,
      turnQuotaReadings: options.turnQuotaReadings ? options.turnQuotaReadings() : undefined,
      isFoldOpen: options.isFoldOpen,
    })
  })

  const rows = createMemo(() => snapshot().rows)
  const projection = createMemo(() => snapshot().projection)
  const sessionNotices = createMemo(() => snapshot().sessionNotices)
  const activeTurnId = createMemo(() => snapshot().activeTurnId)

  return {
    snapshot,
    rows,
    projection,
    sessionNotices,
    activeTurnId,
  }
}
