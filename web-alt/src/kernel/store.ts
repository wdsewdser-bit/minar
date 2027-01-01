import { withdrawInput, type InputWithdrawal } from '../protocol/features/timeline/withdrawInput.ts'
import { type Accessor, batch, createSignal } from 'solid-js'
import { approvalBadge, readApprovalInbox } from '../protocol/features/approvals/approvals.ts'
import { readConstraintView } from '../protocol/features/composer/sessionConstraint.ts'
import { rawError } from '../protocol/lib/errors.ts'
import { compareSeq, laterSeq } from '../protocol/lib/seq.ts'
import { probeAuthSession } from '../protocol/rpc/auth.ts'
import {
  HarnessRpcClient,
  type RpcNotification,
  type WsConstructor,
} from '../protocol/rpc/client.ts'
import { RpcError } from '../protocol/rpc/codec.ts'
import {
  bootstrapSessionSubscription,
  directoryReplyIsCurrent,
  readArchivedSession,
  readMessageContent,
  readOlderTimeline,
  readSessionEventsNewestFirst,
  readToolContent,
  refreshProviderCatalog,
  SESSION_DIRECTORY_LIMIT,
  type SessionDirectory,
} from '../protocol/rpc/history.ts'
import type {
  AccountMethod,
  NewSession,
  RpcArgs,
  RpcMethod,
  RpcResult,
} from '../protocol/rpc/methods.ts'
import { type SendRetryOptions, sendComposerDraft } from '../protocol/rpc/turn.ts'
import type {
  ApprovalInboxSnapshot,
  AutomationInput,
  AutomationListResponse,
  AutomationRecord,
  AutomationRunResponse,
  AutomationSaveResponse,
  CacheKeepaliveConfig,
  DaemonControlResponse,
  DaemonRecord,
  DecisionSettings,
  DeviceRow,
  EvidenceAddress,
  HistorySearchResult,
  JobRecord,
  LedgerUpdateResponse,
  McpConfig,
  McpStateResponse,
  PairInfo,
  ProviderSave,
  ProviderStatus,
  RevertReply,
  RunReceipt,
  SystemHealthResponse,
} from '../protocol/rpc/wire.ts'
import type { StateAction } from '../protocol/state/actions.ts'
import { needsPartBaseline } from '../protocol/state/applyEvent.ts'
import { PRESET_FEATURES } from '../protocol/state/features.ts'
import { nextLiveBlock } from '../protocol/state/liveBlocks.ts'
import { reduceState } from '../protocol/state/reducer.ts'
import { SessionRevisions } from '../protocol/state/revisions.ts'
import {
  createEmptySession,
  createInitialState,
  isMethodUnsupported,
  partitionSessions,
} from '../protocol/state/selectors.ts'
import type {
  AppState,
  AutoTierSelection,
  ClaudeChannel,
  ConnectionState,
  ContextUsage,
  DeviceScope,
  DurableEvent,
  FeaturePreset,
  HarnessFeatures,
  LedgerNote,
  LifetimeUsage,
  ModelListResponse,
  ModelPoolItem,
  PendingPermission,
  PermissionDecision,
  PermissionRule,
  PinnedItem,
  ProviderDeleteResult,
  QuotaAutomationConfig,
  QuotaBucketStatus,
  RevertMode,
  SessionLiveBlock,
  SessionView,
  SubagentItem,
  TeamBoard,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TimelineMessage,
  UltraDefaultTiers,
  UploadedAttachment,
  UsageResult,
  WorkspaceInfo,
} from '../protocol/types.ts'
import { type AttachmentUploadInput, uploadAttachmentWeb } from './attachments.ts'
import {
  type AuthState,
  ensureAuthenticated,
  interruptTurnWeb,
  logoutWeb,
  pairWithCode,
  resolveInitialServerOrigin,
  resolveRpcWsUrl,
} from './auth.ts'

interface SignalCell<T> {
  (): T
  set(value: T): void
  update(fn: (prev: T) => T): void
}

function createCell<T>(
  initial: T,
  options?: { equals?: false | ((prev: T, next: T) => boolean) },
): SignalCell<T> {
  const [get, set] = createSignal<T>(initial, options)
  const cell = (() => get()) as SignalCell<T>
  cell.set = (value: T) => {
    set(() => value)
  }
  cell.update = (fn: (prev: T) => T) => {
    set((prev) => fn(prev))
  }
  return cell
}

export type {
  AccountMethod,
  ApprovalInboxSnapshot,
  AutomationInput,
  AutomationListResponse,
  AutomationRecord,
  AutomationRunResponse,
  AutomationSaveResponse,
  CacheKeepaliveConfig,
  DaemonControlResponse,
  DaemonRecord,
  DecisionSettings,
  DeviceRow,
  EvidenceAddress,
  HistorySearchResult,
  JobRecord,
  LedgerUpdateResponse,
  McpConfig,
  McpStateResponse,
  NewSession,
  PairInfo,
  ProviderSave,
  ProviderStatus,
  RevertReply,
  RpcArgs,
  RpcMethod,
  RpcResult,
  RunReceipt,
  SystemHealthResponse,
}

export type AutomationItem = AutomationRecord
export type BackgroundJobItem = JobRecord
export type DaemonItem = DaemonRecord

export interface ParsedExplicitModel {
  readonly provider_id: string
  readonly model_id: string
}

export function parseExplicitModel(
  explicitModel: string | null | undefined,
): ParsedExplicitModel | null {
  if (!explicitModel) return null
  const slash = explicitModel.indexOf('/')
  if (slash <= 0 || slash >= explicitModel.length - 1) return null
  return {
    provider_id: explicitModel.slice(0, slash),
    model_id: explicitModel.slice(slash + 1),
  }
}

const EMPTY_EVENTS: DurableEvent[] = []
const EMPTY_MESSAGES: readonly TimelineMessage[] = []
const EMPTY_PERMISSIONS: readonly PendingPermission[] = []
const EMPTY_STRINGS: readonly string[] = []
const EMPTY_PINNED: readonly PinnedItem[] = []
const EMPTY_NOTES: readonly LedgerNote[] = []
const EMPTY_CHECKPOINTS: readonly string[] = []
const DEFAULT_GLOBAL_CONTEXT_WINDOW = 256_000
const DECISION_WARM_INTERVAL_MS = 30_000

export interface EventsVersion {
  /** Exact array identity owned by the reducer so `foldEvents` WeakMap caches stay O(1). */
  readonly list: DurableEvent[]
  readonly length: number
}

export interface SessionMeta {
  readonly session_id: string
  readonly title: string
  readonly workspaceId: string | undefined
  readonly workspacePath: string | undefined
  readonly archived: boolean
  readonly activeRunId: string | null
  readonly pendingCount: number
  readonly historyBeforeSeq: string | undefined
  readonly lastUserAtMs: number | undefined
  readonly lastEventGseq: string | undefined
  readonly lastActivityAtMs: number | undefined
  readonly origin: string | undefined
  readonly policyId: string
  readonly baselineTier: Tier
  readonly activeTier: Tier
  readonly model: string | undefined
  readonly thinking: ThinkingLevel | undefined
  readonly explicitModel: string | null | undefined
  readonly autoTierSelection: AutoTierSelection | undefined
  readonly ultra: boolean
  readonly subagentCount: number
  readonly contextUsage: ContextUsage | null
  readonly checkpointCount: number
  readonly latestCheckpointHash: string | undefined
  readonly ledgerCount: number
  readonly pinnedCount: number
  readonly hasSessionConstraint: boolean
}

export interface SessionSignals {
  readonly sessionId: string
  readonly exists: Accessor<boolean>
  readonly meta: Accessor<SessionMeta>
  readonly eventsVersion: Accessor<EventsVersion>
  readonly messages: Accessor<readonly TimelineMessage[]>
  readonly pendingPermissions: Accessor<readonly PendingPermission[]>
  readonly liveBlockIds: Accessor<readonly string[]>
  readonly contextUsage: Accessor<ContextUsage | undefined>
  readonly lastSeq: Accessor<string>
  readonly pinnedItems: Accessor<readonly PinnedItem[]>
  readonly ledgerNotes: Accessor<readonly LedgerNote[]>
  readonly checkpoints: Accessor<readonly string[]>
  readonly foldedMessageIds: Accessor<readonly string[] | undefined>
  liveBlock(messageId: string): Accessor<SessionLiveBlock | undefined>
}

export interface CacheTtlState {
  readonly remainingMs: number | null
  readonly observedAtMs: number | null
}

export interface MinarStore {
  readonly connection: Accessor<ConnectionState>
  readonly activeSessionId: Accessor<string | null>
  readonly workspaces: Accessor<readonly WorkspaceInfo[]>
  readonly orderedSessionIds: Accessor<readonly string[]>
  readonly archivedSessionIds: Accessor<readonly string[]>
  readonly quotaBuckets: Accessor<readonly QuotaBucketStatus[]>
  readonly quotaBucketsById: Accessor<Record<string, QuotaBucketStatus>>
  readonly cacheTtl: Accessor<CacheTtlState>
  readonly cacheTtlRemainingMs: Accessor<number | null>
  readonly cacheTtlObservedAtMs: Accessor<number | null>
  readonly tiers: Accessor<readonly TierBindingInfo[]>
  readonly availableModels: Accessor<readonly ModelPoolItem[]>
  readonly features: Accessor<HarnessFeatures>
  readonly activePreset: Accessor<FeaturePreset | undefined>
  readonly notices: Accessor<readonly string[]>
  session(sessionId: string): SessionSignals
  liveBlock(sessionId: string, messageId: string): Accessor<SessionLiveBlock | undefined>
  dispatch(action: StateAction): void
  applySessionPatch(sessionId: string, patch: Record<string, unknown>, seq?: string): void
  isFoldOpen(key: string): boolean
  setFoldOpen(key: string, open: boolean): void
  toggleFold(key: string): boolean
  clearFoldState(): void
  getRawState(): AppState
  getRawSession(sessionId: string): SessionView | undefined
}

function sameStringArray(a: readonly string[], b: readonly string[]): boolean {
  if (a === b) return true
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false
  }
  return true
}

function samePinnedItems(a: readonly PinnedItem[], b: readonly PinnedItem[]): boolean {
  if (a === b) return true
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    const left = a[i]
    const right = b[i]
    if (
      left.target_kind !== right.target_kind ||
      left.target_id !== right.target_id ||
      left.label !== right.label ||
      left.pinned !== right.pinned
    ) {
      return false
    }
  }
  return true
}

function sameLedgerNotes(a: readonly LedgerNote[], b: readonly LedgerNote[]): boolean {
  if (a === b) return true
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    const left = a[i]
    const right = b[i]
    if (
      left.note_id !== right.note_id ||
      left.session_id !== right.session_id ||
      left.kind !== right.kind ||
      left.task_key !== right.task_key ||
      left.status !== right.status ||
      left.content !== right.content ||
      left.evidence_seq !== right.evidence_seq ||
      left.evidence_status !== right.evidence_status ||
      left.is_pinned !== right.is_pinned ||
      left.source !== right.source
    ) {
      return false
    }
  }
  return true
}

function sameEventsVersion(a: EventsVersion, b: EventsVersion): boolean {
  return a.list === b.list && a.length === b.length
}

function sameAutoTierSelection(
  a: AutoTierSelection | undefined,
  b: AutoTierSelection | undefined,
): boolean {
  if (a === b) return true
  if (!a || !b) return false
  return (
    a.tier_auto === b.tier_auto &&
    a.effort_auto === b.effort_auto &&
    a.baseline_tier === b.baseline_tier &&
    a.baseline_effort === b.baseline_effort
  )
}

function sameContextUsage(
  a: ContextUsage | null | undefined,
  b: ContextUsage | null | undefined,
): boolean {
  if (a === b) return true
  if (!a || !b) return false
  return (
    a.context_tokens === b.context_tokens &&
    a.context_window === b.context_window &&
    a.context_window_source === b.context_window_source &&
    a.physical_window === b.physical_window &&
    a.epoch_no === b.epoch_no &&
    a.clamped === b.clamped &&
    a.used_percent === b.used_percent &&
    a.source === b.source &&
    a.provider_id === b.provider_id &&
    a.model_id === b.model_id &&
    a.observed_at_ms === b.observed_at_ms &&
    a.settled === b.settled
  )
}

function sameSessionMeta(a: SessionMeta, b: SessionMeta): boolean {
  return (
    a.session_id === b.session_id &&
    a.title === b.title &&
    a.workspaceId === b.workspaceId &&
    a.workspacePath === b.workspacePath &&
    a.archived === b.archived &&
    a.activeRunId === b.activeRunId &&
    a.pendingCount === b.pendingCount &&
    a.historyBeforeSeq === b.historyBeforeSeq &&
    a.lastUserAtMs === b.lastUserAtMs &&
    a.lastEventGseq === b.lastEventGseq &&
    a.lastActivityAtMs === b.lastActivityAtMs &&
    a.origin === b.origin &&
    a.policyId === b.policyId &&
    a.baselineTier === b.baselineTier &&
    a.activeTier === b.activeTier &&
    a.model === b.model &&
    a.thinking === b.thinking &&
    a.explicitModel === b.explicitModel &&
    sameAutoTierSelection(a.autoTierSelection, b.autoTierSelection) &&
    a.ultra === b.ultra &&
    a.subagentCount === b.subagentCount &&
    sameContextUsage(a.contextUsage, b.contextUsage) &&
    a.checkpointCount === b.checkpointCount &&
    a.latestCheckpointHash === b.latestCheckpointHash &&
    a.ledgerCount === b.ledgerCount &&
    a.pinnedCount === b.pinnedCount &&
    a.hasSessionConstraint === b.hasSessionConstraint
  )
}

function sameLiveBlock(a: SessionLiveBlock | undefined, b: SessionLiveBlock | undefined): boolean {
  if (a === b) return true
  if (!a || !b) return false
  return (
    a.session_id === b.session_id &&
    a.message_id === b.message_id &&
    a.rev === b.rev &&
    a.text === b.text &&
    a.reasoning === b.reasoning &&
    a.role === b.role &&
    a.thinking_tokens === b.thinking_tokens &&
    a.updated_at_ms === b.updated_at_ms &&
    a.lastEventSeq === b.lastEventSeq
  )
}

function sameWorkspaces(a: readonly WorkspaceInfo[], b: readonly WorkspaceInfo[]): boolean {
  if (a === b) return true
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    const left = a[i]
    const right = b[i]
    if (
      left.workspace_id !== right.workspace_id ||
      left.path_display !== right.path_display ||
      left.exists !== right.exists ||
      left.session_count !== right.session_count ||
      left.last_active_at_ms !== right.last_active_at_ms
    ) {
      return false
    }
  }
  return true
}

function isTier(value: unknown): value is Tier {
  return value === 'low' || value === 'med' || value === 'high' || value === 'xhigh'
}

function isThinkingLevel(value: unknown): value is ThinkingLevel {
  return (
    value === 'off' ||
    value === 'low' ||
    value === 'medium' ||
    value === 'high' ||
    value === 'xhigh' ||
    value === 'max' ||
    value === 'persistent'
  )
}

function isAutoTierSelection(value: unknown): value is AutoTierSelection {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return false
  const candidate = value as Partial<AutoTierSelection>
  return (
    typeof candidate.tier_auto === 'boolean' &&
    typeof candidate.effort_auto === 'boolean' &&
    isTier(candidate.baseline_tier) &&
    isThinkingLevel(candidate.baseline_effort)
  )
}

function extractSessionMeta(s: SessionView, hasSessionConstraint = false): SessionMeta {
  return {
    session_id: s.session_id,
    title: s.title,
    workspaceId: s.workspaceId,
    workspacePath: s.workspacePath,
    archived: Boolean(s.archived),
    activeRunId: s.archived ? null : s.activeRunId,
    pendingCount: s.pendingPermissions.length,
    historyBeforeSeq: s.historyBeforeSeq,
    lastUserAtMs: s.lastUserAtMs,
    lastEventGseq: s.lastEventGseq,
    lastActivityAtMs: s.lastActivityAtMs,
    origin: s.origin ?? undefined,
    policyId: s.policyId ?? 'default',
    baselineTier: s.baselineTier,
    activeTier: s.activeTier,
    model: s.model,
    thinking: s.thinking,
    explicitModel: s.explicitModel,
    autoTierSelection: s.autoTierSelection,
    ultra: Boolean(s.ultra),
    subagentCount: s.subagentCount ?? 0,
    contextUsage: s.contextUsage ?? null,
    checkpointCount: s.checkpoints.length,
    latestCheckpointHash:
      s.checkpoints.length > 0 ? s.checkpoints[s.checkpoints.length - 1] : undefined,
    ledgerCount: s.ledgerNotes.length,
    pinnedCount: s.pinnedItems.length,
    hasSessionConstraint,
  }
}

function emptySessionMeta(sessionId: string): SessionMeta {
  return extractSessionMeta(createEmptySession(sessionId))
}

interface InternalSessionSignals {
  readonly publicView: SessionSignals
  readonly exists: SignalCell<boolean>
  readonly meta: SignalCell<SessionMeta>
  readonly eventsVersion: SignalCell<EventsVersion>
  readonly messages: SignalCell<readonly TimelineMessage[]>
  readonly pendingPermissions: SignalCell<readonly PendingPermission[]>
  readonly liveBlockIds: SignalCell<readonly string[]>
  readonly contextUsage: SignalCell<ContextUsage | undefined>
  readonly lastSeq: SignalCell<string>
  readonly pinnedItems: SignalCell<readonly PinnedItem[]>
  readonly ledgerNotes: SignalCell<readonly LedgerNote[]>
  readonly checkpoints: SignalCell<readonly string[]>
  readonly foldedMessageIds: SignalCell<readonly string[] | undefined>
  readonly liveBlocksMap: Map<string, SignalCell<SessionLiveBlock | undefined>>
  readonly liveBlockValues: Map<string, SessionLiveBlock | undefined>
  getOrCreateLiveBlock(
    messageId: string,
    initial?: SessionLiveBlock,
  ): SignalCell<SessionLiveBlock | undefined>
  syncFromSession(
    prev: SessionView | undefined,
    prevEventLen: number,
    next: SessionView,
    hasSessionConstraint?: boolean,
  ): void
  resetDeleted(): void
}

function syncCellIfChanged<T>(cell: SignalCell<T>, force: boolean, prevVal: T, nextVal: T): void {
  if (force || nextVal !== prevVal) cell.set(nextVal)
}

function reconcileSessionLiveBlocks(
  liveBlockValues: Map<string, SessionLiveBlock | undefined>,
  liveBlocksMap: Map<string, SignalCell<SessionLiveBlock | undefined>>,
  liveBlockIds: SignalCell<readonly string[]>,
  nextBlocks: Record<string, SessionLiveBlock>,
): void {
  const nextLiveIds = Object.keys(nextBlocks)
  for (const oldId of [...liveBlockValues.keys()]) {
    if (!(oldId in nextBlocks)) {
      liveBlockValues.delete(oldId)
      liveBlocksMap.get(oldId)?.set(undefined)
    }
  }
  for (const msgId of nextLiveIds) {
    const nextBlock = nextBlocks[msgId]
    if (!sameLiveBlock(liveBlockValues.get(msgId), nextBlock)) {
      liveBlockValues.set(msgId, nextBlock)
      liveBlocksMap.get(msgId)?.set(nextBlock)
    }
  }
  liveBlockIds.set(nextLiveIds)
}

function resolveSessionPatchConstraint(patch: Record<string, unknown>): boolean | undefined {
  if (typeof patch.has_session_constraint === 'boolean') return patch.has_session_constraint
  if (
    typeof patch.session_constraint === 'object' &&
    patch.session_constraint !== null &&
    !Array.isArray(patch.session_constraint)
  ) {
    const candidate = patch.session_constraint as { text?: unknown }
    return typeof candidate.text === 'string' && candidate.text.trim().length > 0
  }
  return undefined
}

function resolvePatchExplicitModel(
  value: unknown,
  fallback: string | null | undefined,
): string | null | undefined {
  if (value === null) return null
  return typeof value === 'string' ? value : fallback
}

function resolvePatchThinking(
  value: unknown,
  fallback: ThinkingLevel | undefined,
): ThinkingLevel | undefined {
  if (value === null) return undefined
  return isThinkingLevel(value) ? value : fallback
}

function mergeSessionPatchView(
  existing: SessionView,
  patch: Record<string, unknown>,
  seq?: string,
): SessionView {
  const patchFeatures =
    typeof patch.features === 'object' && patch.features !== null && !Array.isArray(patch.features)
      ? (patch.features as Partial<HarnessFeatures>)
      : undefined
  const activeTier = isTier(patch.active_tier)
    ? patch.active_tier
    : isTier(patch.baseline_tier)
      ? patch.baseline_tier
      : existing.activeTier

  let updated: SessionView = {
    ...existing,
    lastSeq: seq ? laterSeq(seq, existing.lastSeq) : existing.lastSeq,
    title: typeof patch.title === 'string' ? patch.title : existing.title,
    archived: typeof patch.archived === 'boolean' ? patch.archived : existing.archived,
    policyId: typeof patch.policy_id === 'string' ? patch.policy_id : existing.policyId,
    turnQuotaEnabled:
      typeof patchFeatures?.enable_turn_quota === 'boolean'
        ? patchFeatures.enable_turn_quota
        : existing.turnQuotaEnabled,
    baselineTier: isTier(patch.baseline_tier) ? patch.baseline_tier : existing.baselineTier,
    activeTier,
    explicitModel: resolvePatchExplicitModel(patch.explicit_model, existing.explicitModel),
    thinking: resolvePatchThinking(patch.thinking, existing.thinking),
    autoTierSelection: isAutoTierSelection(patch.auto_tier_selection)
      ? { ...patch.auto_tier_selection }
      : existing.autoTierSelection,
    subagentCount:
      typeof patch.subagent_count === 'number' ? patch.subagent_count : existing.subagentCount,
  }
  if (typeof patch.ultra === 'boolean') {
    updated = {
      ...updated,
      ultra: patch.ultra,
      ...(seq ? { ultraSeq: laterSeq(seq, existing.ultraSeq ?? '0') } : {}),
    }
  }
  if (typeof updated.explicitModel === 'string' && typeof updated.thinking === 'string') {
    updated = {
      ...updated,
      thinkingByModel: { ...updated.thinkingByModel, [updated.explicitModel]: updated.thinking },
    }
  }
  return updated
}

function createInternalSessionSignals(
  sessionId: string,
  initial?: SessionView,
  initialHasConstraint = false,
): InternalSessionSignals {
  const exists = createCell<boolean>(Boolean(initial))
  const meta = createCell<SessionMeta>(
    initial ? extractSessionMeta(initial, initialHasConstraint) : emptySessionMeta(sessionId),
    { equals: sameSessionMeta },
  )
  const eventsVersion = createCell<EventsVersion>(
    initial
      ? { list: initial.events, length: initial.events.length }
      : { list: EMPTY_EVENTS, length: 0 },
    { equals: sameEventsVersion },
  )
  const messages = createCell<readonly TimelineMessage[]>(
    initial ? initial.messages : EMPTY_MESSAGES,
  )
  const pendingPermissions = createCell<readonly PendingPermission[]>(
    initial ? initial.pendingPermissions : EMPTY_PERMISSIONS,
  )
  const liveBlockIds = createCell<readonly string[]>(
    initial ? Object.keys(initial.liveBlocks) : EMPTY_STRINGS,
    {
      equals: sameStringArray,
    },
  )
  const contextUsage = createCell<ContextUsage | undefined>(initial?.contextUsage, {
    equals: sameContextUsage,
  })
  const lastSeq = createCell<string>(initial ? initial.lastSeq : '0')
  const pinnedItems = createCell<readonly PinnedItem[]>(
    initial ? initial.pinnedItems : EMPTY_PINNED,
    {
      equals: samePinnedItems,
    },
  )
  const ledgerNotes = createCell<readonly LedgerNote[]>(
    initial ? initial.ledgerNotes : EMPTY_NOTES,
    {
      equals: sameLedgerNotes,
    },
  )
  const checkpoints = createCell<readonly string[]>(
    initial ? initial.checkpoints : EMPTY_CHECKPOINTS,
    {
      equals: sameStringArray,
    },
  )
  const foldedMessageIds = createCell<readonly string[] | undefined>(initial?.foldedMessageIds)

  const liveBlocksMap = new Map<string, SignalCell<SessionLiveBlock | undefined>>()
  const liveBlockValues = new Map<string, SessionLiveBlock | undefined>()

  if (initial) {
    for (const [msgId, block] of Object.entries(initial.liveBlocks)) {
      liveBlockValues.set(msgId, block)
    }
  }

  const getOrCreateLiveBlock = (
    messageId: string,
    seed?: SessionLiveBlock,
  ): SignalCell<SessionLiveBlock | undefined> => {
    let entry = liveBlocksMap.get(messageId)
    if (!entry) {
      const value = seed ?? liveBlockValues.get(messageId)
      entry = createCell<SessionLiveBlock | undefined>(value, { equals: sameLiveBlock })
      liveBlocksMap.set(messageId, entry)
      if (value !== undefined) liveBlockValues.set(messageId, value)
    }
    return entry
  }

  const syncFromSession = (
    prev: SessionView | undefined,
    prevEventLen: number,
    next: SessionView,
    hasSessionConstraint?: boolean,
  ): void => {
    const force = !prev
    exists.set(true)
    meta.set(extractSessionMeta(next, hasSessionConstraint ?? meta().hasSessionConstraint))

    if (force || next.events !== prev.events || next.events.length !== prevEventLen) {
      eventsVersion.set({ list: next.events, length: next.events.length })
    }
    syncCellIfChanged(messages, force, prev?.messages ?? EMPTY_MESSAGES, next.messages)
    syncCellIfChanged(
      pendingPermissions,
      force,
      prev?.pendingPermissions ?? EMPTY_PERMISSIONS,
      next.pendingPermissions,
    )
    syncCellIfChanged(contextUsage, force, prev?.contextUsage, next.contextUsage)
    syncCellIfChanged(lastSeq, force, prev?.lastSeq ?? '', next.lastSeq)
    syncCellIfChanged(pinnedItems, force, prev?.pinnedItems ?? EMPTY_PINNED, next.pinnedItems)
    syncCellIfChanged(ledgerNotes, force, prev?.ledgerNotes ?? EMPTY_NOTES, next.ledgerNotes)
    syncCellIfChanged(checkpoints, force, prev?.checkpoints ?? EMPTY_CHECKPOINTS, next.checkpoints)
    syncCellIfChanged(foldedMessageIds, force, prev?.foldedMessageIds, next.foldedMessageIds)

    reconcileSessionLiveBlocks(liveBlockValues, liveBlocksMap, liveBlockIds, next.liveBlocks)
  }

  const resetDeleted = (): void => {
    exists.set(false)
    meta.set(emptySessionMeta(sessionId))
    eventsVersion.set({ list: EMPTY_EVENTS, length: 0 })
    messages.set(EMPTY_MESSAGES)
    pendingPermissions.set(EMPTY_PERMISSIONS)
    contextUsage.set(undefined)
    lastSeq.set('0')
    pinnedItems.set(EMPTY_PINNED)
    ledgerNotes.set(EMPTY_NOTES)
    checkpoints.set(EMPTY_CHECKPOINTS)
    foldedMessageIds.set(undefined)
    for (const oldId of [...liveBlockValues.keys()]) {
      liveBlockValues.delete(oldId)
      liveBlocksMap.get(oldId)?.set(undefined)
    }
    liveBlockIds.set(EMPTY_STRINGS)
  }

  const publicView: SessionSignals = {
    sessionId,
    exists,
    meta,
    eventsVersion,
    messages,
    pendingPermissions,
    liveBlockIds,
    contextUsage,
    lastSeq,
    pinnedItems,
    ledgerNotes,
    checkpoints,
    foldedMessageIds,
    liveBlock(messageId: string): Accessor<SessionLiveBlock | undefined> {
      return getOrCreateLiveBlock(messageId)
    },
  }

  return {
    publicView,
    exists,
    meta,
    eventsVersion,
    messages,
    pendingPermissions,
    liveBlockIds,
    contextUsage,
    lastSeq,
    pinnedItems,
    ledgerNotes,
    checkpoints,
    foldedMessageIds,
    liveBlocksMap,
    liveBlockValues,
    getOrCreateLiveBlock,
    syncFromSession,
    resetDeleted,
  }
}

/**
 * Fine-grained NSH signal store wrapping Minar's pure `reduceState` + `nextLiveBlock`.
 *
 * Performance guarantees:
 * 1. `stream.snapshot` bypasses `reduceState` completely and updates ONLY the target message's
 *    per-message signal (plus `liveBlockIds` if a streaming ID appeared for the first time).
 * 2. Durable appends preserve raw `session.events` array identity in `eventsVersion` so
 *    `foldEvents` / `getSessionTimelineProjection` advance in O(1).
 * 3. `orderedSessionIds`, `archivedSessionIds`, `meta`, `ledgerNotes`, `pinnedItems`, and
 *    `checkpoints` are equality-checked so unrelated events never trigger re-renders.
 * 4. Fold open/closed state lives outside `<List>` cells in per-key `Signal<boolean>` entries.
 */
export function createMinarStore(initial?: AppState): MinarStore {
  let rawState: AppState = initial ?? createInitialState()

  const initialPartition = partitionSessions(rawState.sessions)
  const connection = createCell<ConnectionState>(rawState.connection)
  const activeSessionId = createCell<string | null>(rawState.activeSessionId)
  const workspaces = createCell<readonly WorkspaceInfo[]>(rawState.workspaces, {
    equals: sameWorkspaces,
  })
  const orderedSessionIds = createCell<readonly string[]>(
    initialPartition.active.map((s) => s.session_id),
    { equals: sameStringArray },
  )
  const archivedSessionIds = createCell<readonly string[]>(
    initialPartition.archived.map((s) => s.session_id),
    { equals: sameStringArray },
  )
  const quotaBucketsById = createCell<Record<string, QuotaBucketStatus>>(rawState.quotaBuckets)
  const quotaBuckets = createCell<readonly QuotaBucketStatus[]>(
    Object.values(rawState.quotaBuckets),
  )
  const cacheTtlRemainingMs = createCell<number | null>(rawState.cacheTtlRemainingMs)
  const cacheTtlObservedAtMs = createCell<number | null>(rawState.cacheTtlObservedAtMs)
  const cacheTtl = createCell<CacheTtlState>(
    {
      remainingMs: rawState.cacheTtlRemainingMs,
      observedAtMs: rawState.cacheTtlObservedAtMs,
    },
    { equals: (a, b) => a.remainingMs === b.remainingMs && a.observedAtMs === b.observedAtMs },
  )
  const tiers = createCell<readonly TierBindingInfo[]>(rawState.tiers)
  const availableModels = createCell<readonly ModelPoolItem[]>(rawState.availableModels)
  const features = createCell<HarnessFeatures>(rawState.features)
  const activePreset = createCell<FeaturePreset | undefined>(rawState.activePreset ?? undefined)
  const notices = createCell<readonly string[]>(rawState.notices)

  const sessionMap = new Map<string, InternalSessionSignals>()
  const foldMap = new Map<string, SignalCell<boolean>>()
  const sessionConstraintMap = new Map<string, boolean>()
  const hasConstraintFor = (sessionId: string): boolean =>
    sessionConstraintMap.get(sessionId) === true

  const getOrCreateSession = (sessionId: string): InternalSessionSignals => {
    let entry = sessionMap.get(sessionId)
    if (!entry) {
      entry = createInternalSessionSignals(
        sessionId,
        rawState.sessions[sessionId],
        hasConstraintFor(sessionId),
      )
      sessionMap.set(sessionId, entry)
    }
    return entry
  }

  const getOrCreateFold = (key: string): SignalCell<boolean> => {
    let entry = foldMap.get(key)
    if (!entry) {
      entry = createCell<boolean>(false)
      foldMap.set(key, entry)
    }
    return entry
  }

  interface PendingLiveUpdate {
    readonly sessionId: string
    readonly messageId: string
    readonly block: SessionLiveBlock
    readonly addedNewId: boolean
  }

  const pendingLiveUpdates = new Map<string, PendingLiveUpdate>()
  let liveFlushRafId: number | null = null

  const flushPendingLiveSnapshots = (): void => {
    if (liveFlushRafId !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(liveFlushRafId)
    }
    liveFlushRafId = null
    if (pendingLiveUpdates.size === 0) return

    const touchedSessionsWithNewId = new Set<string>()
    batch(() => {
      for (const item of pendingLiveUpdates.values()) {
        const tracked = sessionMap.get(item.sessionId)
        if (!tracked) continue
        tracked.liveBlockValues.set(item.messageId, item.block)
        tracked.liveBlocksMap.get(item.messageId)?.set(item.block)
        if (item.addedNewId) touchedSessionsWithNewId.add(item.sessionId)
      }
      for (const sid of touchedSessionsWithNewId) {
        const sess = rawState.sessions[sid]
        const tracked = sessionMap.get(sid)
        if (sess && tracked) {
          tracked.liveBlockIds.set(Object.keys(sess.liveBlocks))
        }
      }
    })
    pendingLiveUpdates.clear()
  }

  const applyStreamSnapshot = (
    block: Extract<StateAction, { type: 'stream.snapshot' }>['block'],
  ): boolean => {
    const existingSession = rawState.sessions[block.session_id]
    if (!existingSession) return false
    const next = nextLiveBlock(existingSession, block)
    if (!next) return true
    const prev = existingSession.liveBlocks[block.message_id]
    if (sameLiveBlock(prev, next)) return true

    const existed = prev !== undefined
    existingSession.liveBlocks[block.message_id] = next
    const tracked = sessionMap.get(block.session_id)
    if (!tracked) return true

    // Coalesce high-frequency WS stream frames to at most 1 reactive flush per browser rAF (60fps),
    // while keeping Node unit tests synchronous and flushing immediately before any durable event.
    if (typeof requestAnimationFrame === 'function') {
      const key = `${block.session_id}\0${block.message_id}`
      const prior = pendingLiveUpdates.get(key)
      pendingLiveUpdates.set(key, {
        sessionId: block.session_id,
        messageId: block.message_id,
        block: next,
        addedNewId: !existed || Boolean(prior?.addedNewId),
      })
      if (liveFlushRafId === null) {
        liveFlushRafId = requestAnimationFrame(flushPendingLiveSnapshots)
      }
      return true
    }

    batch(() => {
      tracked.liveBlockValues.set(block.message_id, next)
      tracked.liveBlocksMap.get(block.message_id)?.set(next)
      if (!existed) {
        tracked.liveBlockIds.set(Object.keys(existingSession.liveBlocks))
      }
    })
    return true
  }

  const syncGlobalSignals = (prevState: AppState, nextState: AppState): void => {
    syncCellIfChanged(connection, false, prevState.connection, nextState.connection)
    syncCellIfChanged(activeSessionId, false, prevState.activeSessionId, nextState.activeSessionId)
    syncCellIfChanged(workspaces, false, prevState.workspaces, nextState.workspaces)
    if (nextState.quotaBuckets !== prevState.quotaBuckets) {
      quotaBucketsById.set(nextState.quotaBuckets)
      quotaBuckets.set(Object.values(nextState.quotaBuckets))
    }
    const ttlChanged =
      nextState.cacheTtlRemainingMs !== prevState.cacheTtlRemainingMs ||
      nextState.cacheTtlObservedAtMs !== prevState.cacheTtlObservedAtMs
    if (ttlChanged) {
      cacheTtlRemainingMs.set(nextState.cacheTtlRemainingMs)
      cacheTtlObservedAtMs.set(nextState.cacheTtlObservedAtMs)
      cacheTtl.set({
        remainingMs: nextState.cacheTtlRemainingMs,
        observedAtMs: nextState.cacheTtlObservedAtMs,
      })
    }
    syncCellIfChanged(tiers, false, prevState.tiers, nextState.tiers)
    syncCellIfChanged(availableModels, false, prevState.availableModels, nextState.availableModels)
    syncCellIfChanged(features, false, prevState.features, nextState.features)
    if (nextState.activePreset !== prevState.activePreset) {
      activePreset.set(nextState.activePreset ?? undefined)
    }
    syncCellIfChanged(notices, false, prevState.notices, nextState.notices)
  }

  const sessionOrderChanged = (prevSess: SessionView | undefined, nextSess: SessionView): boolean =>
    !prevSess ||
    prevSess.archived !== nextSess.archived ||
    prevSess.lastUserAtMs !== nextSess.lastUserAtMs ||
    prevSess.lastActivityAtMs !== nextSess.lastActivityAtMs ||
    prevSess.lastEventGseq !== nextSess.lastEventGseq

  const syncSessionsSignals = (
    prevState: AppState,
    nextState: AppState,
    prevEventLens: ReadonlyMap<string, number>,
  ): void => {
    if (nextState.sessions === prevState.sessions) return
    let orderMayHaveChanged = false
    for (const sid in prevState.sessions) {
      if (!(sid in nextState.sessions)) {
        sessionMap.get(sid)?.resetDeleted()
        orderMayHaveChanged = true
      }
    }
    for (const sid in nextState.sessions) {
      const prevSess = prevState.sessions[sid]
      const nextSess = nextState.sessions[sid]
      const prevLen = prevEventLens.get(sid) ?? 0
      if (sessionOrderChanged(prevSess, nextSess)) orderMayHaveChanged = true
      if (prevSess !== nextSess || nextSess.events.length !== prevLen) {
        sessionMap.get(sid)?.syncFromSession(prevSess, prevLen, nextSess)
      }
    }
    if (orderMayHaveChanged) {
      const partitioned = partitionSessions(nextState.sessions)
      orderedSessionIds.set(partitioned.active.map((s) => s.session_id))
      archivedSessionIds.set(partitioned.archived.map((s) => s.session_id))
    }
  }

  const dispatch = (action: StateAction): void => {
    // Fast streaming path: bypass `reduceState`, coalesce rapid snapshots per animation frame.
    if (action.type === 'stream.snapshot' && applyStreamSnapshot(action.block)) return

    // Flush any queued rAF streaming updates synchronously before applying durable state transitions.
    flushPendingLiveSnapshots()

    // General path: snapshot event lengths before in-place reducer appends.
    const prevState = rawState
    const prevEventLens = new Map<string, number>()
    for (const sid in prevState.sessions) {
      prevEventLens.set(sid, prevState.sessions[sid].events.length)
    }

    const nextState = reduceState(prevState, action)
    if (nextState === prevState) return
    rawState = nextState

    batch(() => {
      syncGlobalSignals(prevState, nextState)
      syncSessionsSignals(prevState, nextState, prevEventLens)
    })
  }

  /**
   * Applies an acknowledged `session.update` patch and optional CAS `seq` onto local session metadata
   * without mutating `events` or inserting synthetic log entries.
   */
  const applySessionPatch = (
    sessionId: string,
    patch: Record<string, unknown>,
    seq?: string,
  ): void => {
    const existing = rawState.sessions[sessionId]
    if (!existing) return

    const updated = mergeSessionPatchView(existing, patch, seq)
    const nextConstraint = resolveSessionPatchConstraint(patch)
    if (nextConstraint !== undefined) sessionConstraintMap.set(sessionId, nextConstraint)

    const nextSessions = { ...rawState.sessions, [sessionId]: updated }
    rawState = { ...rawState, sessions: nextSessions }

    batch(() => {
      sessionMap
        .get(sessionId)
        ?.syncFromSession(existing, existing.events.length, updated, hasConstraintFor(sessionId))
      if (updated.archived !== existing.archived) {
        const partitioned = partitionSessions(nextSessions)
        orderedSessionIds.set(partitioned.active.map((s) => s.session_id))
        archivedSessionIds.set(partitioned.archived.map((s) => s.session_id))
      }
    })
  }

  return {
    connection,
    activeSessionId,
    workspaces,
    orderedSessionIds,
    archivedSessionIds,
    quotaBuckets,
    quotaBucketsById,
    cacheTtl,
    cacheTtlRemainingMs,
    cacheTtlObservedAtMs,
    tiers,
    availableModels,
    features,
    activePreset,
    notices,
    session(sessionId: string): SessionSignals {
      return getOrCreateSession(sessionId).publicView
    },
    liveBlock(sessionId: string, messageId: string): Accessor<SessionLiveBlock | undefined> {
      return getOrCreateSession(sessionId).publicView.liveBlock(messageId)
    },
    dispatch,
    applySessionPatch,
    isFoldOpen(key: string): boolean {
      return getOrCreateFold(key)()
    },
    setFoldOpen(key: string, open: boolean): void {
      getOrCreateFold(key).set(open)
    },
    toggleFold(key: string): boolean {
      const entry = getOrCreateFold(key)
      const next = !entry()
      entry.set(next)
      return next
    },
    clearFoldState(): void {
      batch(() => {
        for (const entry of foldMap.values()) {
          entry.set(false)
        }
      })
    },
    getRawState(): AppState {
      return rawState
    },
    getRawSession(sessionId: string): SessionView | undefined {
      return rawState.sessions[sessionId]
    },
  }
}

export interface MinarControllerOptions {
  store?: MinarStore
  origin?: string
  keepHome?: boolean
  fetchImpl?: typeof fetch
  WebSocketImpl?: WsConstructor
}

export interface SendMessageOptions {
  sessionId?: string
  text: string
  attachments?: string[]
  delivery?: 'queue' | 'steer'
  onClear?: () => void
  retry?: SendRetryOptions
}

export interface RevertUndoState {
  readonly sessionId: string
}

export interface MinarController {
  readonly store: MinarStore
  readonly isWeb: boolean
  readonly serverOrigin: Accessor<string>
  readonly authState: Accessor<AuthState>
  readonly authError: Accessor<string | null>
  readonly bootstrapping: Accessor<boolean>
  readonly recoveryPaused: Accessor<boolean>
  readonly providers: Accessor<readonly ProviderStatus[]>
  readonly catalogLoaded: Accessor<boolean>
  readonly approvalInbox: Accessor<ApprovalInboxSnapshot | null>
  readonly approvalBadgeText: Accessor<string>
  readonly sending: Accessor<boolean>
  readonly systemHealth: Accessor<SystemHealthResponse | null>
  readonly usageSnapshot: Accessor<Partial<UsageResult> | null>
  readonly lifetimeUsage: Accessor<LifetimeUsage | null>
  readonly cacheKeepalive: Accessor<CacheKeepaliveConfig | null>
  readonly decisionSettings: Accessor<DecisionSettings | null>
  readonly ultraDefaultTiers: Accessor<UltraDefaultTiers | null>
  readonly globalContextWindow: Accessor<number>
  readonly globalMaxOutputTokens: Accessor<number | null>
  readonly automations: Accessor<readonly AutomationItem[]>
  readonly jobs: Accessor<readonly BackgroundJobItem[]>
  readonly daemons: Accessor<readonly DaemonItem[]>
  readonly subagentsBySession: Accessor<Record<string, readonly SubagentItem[]>>
  readonly teamBoardsBySession: Accessor<Record<string, TeamBoard | undefined>>
  readonly lastRevertUndo: Accessor<RevertUndoState | null>

  // Connection & Auth
  client(): HarnessRpcClient | null
  onLiveEvent(listener: (event: DurableEvent) => void): () => void
  start(originOverride?: string): Promise<AuthState>
  pair(codeOrToken: string, label?: string): Promise<AuthState>
  switchServer(newOrigin: string): Promise<AuthState>
  disconnect(): void
  reconnect(): Promise<void>
  rebaseline(): Promise<void>
  wake(): void

  // Capability & Permission helpers
  canCall(method: RpcMethod, requiredScope?: DeviceScope): boolean
  canManage(): boolean

  // Session & Turn Operations
  selectSession(sessionId: string, title?: string): Promise<void>
  createSession(params: NewSession): Promise<string | undefined>
  updateSession(sessionId: string, patch: Record<string, unknown>): Promise<void>
  deleteSession(sessionId: string): Promise<void>
  forkSession(sessionId?: string, fromSeq?: string, title?: string): Promise<string | undefined>
  previewRevert(sessionId: string, beforeMessageId: string, mode: RevertMode): Promise<unknown>
  revertSession(
    sessionId: string,
    mode: RevertMode,
    beforeMessageId?: string,
    undo?: boolean,
  ): Promise<RevertReply>
  sendMessage(options: SendMessageOptions): Promise<boolean>
  interruptTurn(
    sessionId?: string,
    runId?: string,
  ): Promise<{ status: 'requested' | 'already_terminal' }>
  cancelQueuedInput(sessionId: string, inputId: string): Promise<InputWithdrawal>
  skipPrefetch(sessionId: string, callId: string): Promise<void>
  togglePin(sessionId: string, targetKind: string, targetId: string, pinned: boolean): Promise<void>
  searchHistory(sessionId: string, query: string, cursor?: string): Promise<HistorySearchResult>
  getSessionDetails(
    sessionId: string,
    includeTower?: boolean,
  ): Promise<{
    summary?: { subagent_count?: number }
    tower_summary?: unknown
    view_revision: string
  }>
  uploadAttachment(sessionId: string, file: AttachmentUploadInput): Promise<UploadedAttachment>
  replyPermission(
    permissionId: string,
    decision: PermissionDecision,
    rule?: PermissionRule,
  ): Promise<void>
  loadOlderHistory(sessionId?: string): Promise<boolean>
  loadDeferredToolContent(sessionId: string, seq: string): Promise<void>
  loadDeferredMessageContent(
    sessionId: string,
    messageId: string,
    field: 'text' | 'reasoning',
  ): Promise<void>
  refreshApprovalInbox(): Promise<ApprovalInboxSnapshot | null>

  // Inspector Data Operations
  refreshJobsAndDaemons(sessionId?: string): Promise<void>
  cancelJob(jobId: string, sessionId?: string): Promise<void>
  controlDaemon(
    daemonId: string,
    action: 'start' | 'stop' | 'restart' | 'logs',
    sessionId?: string,
  ): Promise<DaemonControlResponse>
  loadSubagents(
    sessionId: string,
    includeTeamBoard?: boolean,
  ): Promise<{ items: SubagentItem[]; team_board?: TeamBoard }>
  stopSubagent(sessionId: string, subagentId: string): Promise<void>
  loadChildSessionEvents(childSessionId: string): Promise<DurableEvent[]>
  updateLedger(params: RpcArgs<'ledger.update'>[0]): Promise<LedgerUpdateResponse>
  readLedgerEvidence(address: EvidenceAddress): Promise<unknown>
  refreshAutomations(): Promise<AutomationListResponse>
  saveAutomation(automation: AutomationInput): Promise<AutomationSaveResponse>
  deleteAutomation(id: string): Promise<void>
  runAutomation(id: string): Promise<AutomationRunResponse>

  // Usage, Health, Quota & Receipt Operations
  refreshUsage(refresh?: boolean): Promise<void>
  refreshLifetimeUsage(): Promise<void>
  refreshSystemHealth(): Promise<SystemHealthResponse | null>
  loadRunReceipt(sessionId: string, runId: string): Promise<RunReceipt>
  warmDecision(): void

  // Settings RPC Facade
  refreshProviders(): Promise<void>
  checkProvider(providerId: string): Promise<void>
  saveProvider(provider: ProviderSave): Promise<void>
  deleteProvider(providerId: string, force: boolean): Promise<ProviderDeleteResult>
  setProviderContextWindow(providerId: string, contextWindow: number | null): Promise<void>
  listModels(): Promise<ModelListResponse>
  setModelEnabled(params: RpcArgs<'model.set_enabled'>[0]): Promise<void>
  listProjectTiers(workspaceId: string): Promise<TierBindingInfo[]>
  saveTier(params: RpcArgs<'tier.set'>[0]): Promise<void>
  loadFeatures(scope: 'machine' | 'session', id?: string): Promise<RpcResult<'features.get'>>
  saveFeatures(params: RpcArgs<'features.set'>[0]): Promise<void>
  loadClaudeChannel(): Promise<ClaudeChannel>
  saveClaudeChannel(channel: ClaudeChannel): Promise<ClaudeChannel>
  loadCacheKeepalive(): Promise<CacheKeepaliveConfig>
  saveCacheKeepalive(config: CacheKeepaliveConfig): Promise<CacheKeepaliveConfig>
  loadQuotaAutomation(): Promise<QuotaAutomationConfig>
  saveQuotaAutomation(config: QuotaAutomationConfig): Promise<QuotaAutomationConfig>
  loadMcp(): Promise<McpStateResponse>
  saveMcp(config: McpConfig): Promise<McpStateResponse>
  reconnectMcp(server?: string): Promise<McpStateResponse>
  loadDecision(): Promise<DecisionSettings>
  saveDecision(config: Partial<DecisionSettings>, apiKey?: string): Promise<DecisionSettings>
  deleteDecisionKey(keyId: string): Promise<DecisionSettings>
  accountAction(
    method: AccountMethod,
    params?: Record<string, unknown>,
  ): Promise<Record<string, unknown>>
  listDevices(): Promise<DeviceRow[]>
  createPair(label: string, scopes: string[], ttlSeconds?: number): Promise<PairInfo>
  revokeDevice(deviceId: string): Promise<void>
  logout(): Promise<void>
}

function omitSessionKey<T>(record: Record<string, T>, sessionId: string): Record<string, T> {
  if (!(sessionId in record)) return record
  const next: Record<string, T> = {}
  for (const [key, value] of Object.entries(record)) {
    if (key !== sessionId) next[key] = value
  }
  return next
}

/**
 * High-level facade wiring `HarnessRpcClient` + `createMinarStore` + dual-target `auth.ts`
 * + `attachments.ts` + full Minar Agent RPC surface (session management, inspector data,
 * usage/health/receipts, and complete settings facade).
 */
export function createMinarController(options: MinarControllerOptions = {}): MinarController {
  const store = options.store ?? createMinarStore()
  const isWeb = true
  const fetchImpl = options.fetchImpl ?? fetch
  const keepHome = options.keepHome ?? false

  const serverOrigin = createCell<string>(options.origin ?? '')
  const authState = createCell<AuthState>({ mode: 'unauthenticated' })
  const authError = createCell<string | null>(null)
  const bootstrapping = createCell<boolean>(false)
  const recoveryPaused = createCell<boolean>(false)
  const providers = createCell<readonly ProviderStatus[]>([])
  const catalogLoaded = createCell<boolean>(false)
  const approvalInbox = createCell<ApprovalInboxSnapshot | null>(null)
  const approvalBadgeText = createCell<string>('')
  const sending = createCell<boolean>(false)

  const systemHealth = createCell<SystemHealthResponse | null>(null)
  const usageSnapshot = createCell<Partial<UsageResult> | null>(null)
  const usageSessionId = createCell<string | null>(null)
  let usageGeneration = 0
  const lifetimeUsage = createCell<LifetimeUsage | null>(null)
  let lifetimeGeneration = 0
  const cacheKeepalive = createCell<CacheKeepaliveConfig | null>(null)
  const decisionSettings = createCell<DecisionSettings | null>(null)
  const ultraDefaultTiers = createCell<UltraDefaultTiers | null>(null)
  const globalContextWindow = createCell<number>(DEFAULT_GLOBAL_CONTEXT_WINDOW)
  const globalMaxOutputTokens = createCell<number | null>(null)
  const automations = createCell<readonly AutomationItem[]>([])
  const jobs = createCell<readonly BackgroundJobItem[]>([])
  const daemons = createCell<readonly DaemonItem[]>([])
  const subagentsBySession = createCell<Record<string, readonly SubagentItem[]>>({})
  const teamBoardsBySession = createCell<Record<string, TeamBoard | undefined>>({})
  const lastRevertUndo = createCell<RevertUndoState | null>(null)

  let activeClient: HarnessRpcClient | null = null
  let lastDirectoryGseq: string | undefined
  let directoryWanted = '0'
  let directoryTimer: ReturnType<typeof setTimeout> | undefined
  let directoryInFlight = false
  let directoryGeneration = 0
  const resetDirectoryRefresh = () => {
    if (directoryTimer !== undefined) clearTimeout(directoryTimer)
    directoryTimer = undefined
    directoryInFlight = false
    lastDirectoryGseq = undefined
    directoryWanted = '0'
    directoryGeneration++
  }
  let archiveLoadGeneration = 0
  let sessionRevisions = new SessionRevisions()
  let lastDecisionWarmMs = Number.NEGATIVE_INFINITY

  const requireClient = (): HarnessRpcClient => {
    const client = activeClient
    if (!client) throw new Error('Not connected to Minar server')
    return client
  }

  const currentScopes = (): readonly DeviceScope[] => {
    const dev = store.connection().device
    if (dev) return dev.scopes
    const auth = authState()
    return auth.mode === 'unauthenticated' ? [] : auth.scopes
  }

  const isMethodAvailable = (method: RpcMethod): boolean => {
    const conn = store.connection()
    return !isMethodUnsupported(conn.advertisedMethods, conn.unsupportedMethods, method)
  }

  const canCall = (method: RpcMethod, requiredScope?: DeviceScope): boolean => {
    const conn = store.connection()
    if (conn.status !== 'connected') return false
    if (!conn.advertisedMethods.includes(method)) return false
    if (conn.unsupportedMethods[method]) return false
    if (requiredScope !== undefined && !currentScopes().includes(requiredScope)) return false
    return true
  }

  const canManage = (): boolean => currentScopes().includes('manage')

  const resetServerScopedCaches = (): void => {
    lastDirectoryGseq = undefined
    sessionRevisions = new SessionRevisions()
    lastDecisionWarmMs = Number.NEGATIVE_INFINITY
    batch(() => {
      approvalInbox.set(null)
      approvalBadgeText.set('')
      systemHealth.set(null)
      usageGeneration++
      usageSnapshot.set(null)
      usageSessionId.set(null)
      lifetimeGeneration++
      lifetimeUsage.set(null)
      cacheKeepalive.set(null)
      decisionSettings.set(null)
      ultraDefaultTiers.set(null)
      globalContextWindow.set(DEFAULT_GLOBAL_CONTEXT_WINDOW)
      globalMaxOutputTokens.set(null)
      automations.set([])
      jobs.set([])
      daemons.set([])
      subagentsBySession.set({})
      teamBoardsBySession.set({})
      lastRevertUndo.set(null)
    })
  }

  const applyMachineFeaturesResponse = (res: RpcResult<'features.get'>): void => {
    batch(() => {
      if (res.ultra_default_tiers !== undefined) {
        ultraDefaultTiers.set(res.ultra_default_tiers)
      }
      if (typeof res.global_context_window === 'number') {
        globalContextWindow.set(res.global_context_window)
      }
      if (
        typeof res.default_max_output_tokens === 'number' ||
        res.default_max_output_tokens === null
      ) {
        globalMaxOutputTokens.set(res.default_max_output_tokens)
      }
      if (res.features) {
        store.dispatch({
          type: 'features.updated',
          features: res.features,
          ...(res.active_preset !== undefined ? { activePreset: res.active_preset } : {}),
        })
      }
    })
  }

  const applyDirectory = (directory: SessionDirectory): void => {
    if (!directoryReplyIsCurrent(directory.directory_gseq, lastDirectoryGseq)) return
    if (directory.directory_gseq !== undefined) lastDirectoryGseq = directory.directory_gseq
    store.dispatch({
      type: 'session.directory_synced',
      items: Array.isArray(directory.items) ? directory.items : [],
      workspaces: directory.workspaces,
      keepHome,
    })
    scheduleDirectoryRefresh('0')
  }

  // A timeline subscription contains only the open conversation and global
  // events. The watermark also advances for unseen conversations. Follow
  // that cursor with incremental directory reads; never subscribe to all
  // histories or poll while nothing changes.
  const scheduleDirectoryRefresh = (gseq: string): void => {
    directoryWanted = laterSeq(gseq, directoryWanted)
    const client = activeClient
    if (!client?.isConnected || lastDirectoryGseq === undefined ||
        compareSeq(directoryWanted, lastDirectoryGseq) <= 0 ||
        directoryTimer !== undefined || directoryInFlight) return
    const generation = directoryGeneration
    directoryTimer = setTimeout(async () => {
      directoryTimer = undefined
      if (activeClient !== client || generation !== directoryGeneration || !client.isConnected) return
      directoryInFlight = true
      const connection = client.initResult
      let ok = false
      try {
        const directory = await client.call('session.list', {
          after_gseq: lastDirectoryGseq,
          limit: SESSION_DIRECTORY_LIMIT,
        })
        if (activeClient !== client || generation !== directoryGeneration || connection !== client.initResult) return
        const previous = lastDirectoryGseq
        applyDirectory(directory)
        // A server returning no newer cursor should not cause a tight retry
        // loop. The next watermark or reconnect can retry.
        ok = lastDirectoryGseq !== undefined && previous !== undefined &&
          compareSeq(lastDirectoryGseq, previous) > 0
      } catch { /* Retry on subsequent watermarks or reconnect, not continuously. */ }
      finally {
        if (activeClient === client && generation === directoryGeneration) {
          directoryInFlight = false
          if (ok) scheduleDirectoryRefresh('0')
        }
      }
    }, 1200)
  }

  const eventListeners = new Set<(event: DurableEvent) => void>()
  const onLiveEvent = (listener: (event: DurableEvent) => void) => {
    eventListeners.add(listener)
    return () => { eventListeners.delete(listener) }
  }
  const handleNotification = (client: HarnessRpcClient, note: RpcNotification): void => {
    if (activeClient !== client) return
    switch (note.type) {
      case 'baseline.commit':
        store.dispatch({
          type: 'baseline.commit',
          baseline: note.baseline,
          logEpoch: note.logEpoch,
          keepHome,
        })
        scheduleDirectoryRefresh(note.baseline.cutGseq)
        return
      case 'watermark':
      case 'resume.synced':
        scheduleDirectoryRefresh(note.gseq)
        return
      case 'event': {
        const sid = note.event.stream_id || 'global'
        if (sid !== 'global' && needsPartBaseline(store.getRawSession(sid), note.event)) {
          void client.rebaselineTimeline().catch(() => {})
          return
        }
        store.dispatch({ type: 'event.received', event: note.event, keepHome })
        // Baselines contain history, not live notifications.
        for (const listener of eventListeners) {
          try { listener(note.event) } catch { /* A UI subscriber cannot interrupt the reducer. */ }
        }
        return
      }
      case 'stream.snapshot':
        store.dispatch({ type: 'stream.snapshot', block: note.block })
        return
      case 'server.warning': {
        const code = note.warning.code
        if (code === 'SESSION_REVOKED') {
          disconnect()
          authState.set({ mode: 'unauthenticated' })
          return
        }
        const message = typeof note.warning.message === 'string' ? note.warning.message : null
        if (message) {
          store.dispatch({ type: 'notice.push', message })
        }
        return
      }
      default:
        return
    }
  }

  const refreshApprovalInbox = async (): Promise<ApprovalInboxSnapshot | null> => {
    const client = activeClient
    if (!client?.isConnected || !isMethodAvailable('permission.inbox')) return null
    const snapshot = await readApprovalInbox(client)
    if (activeClient !== client) return null
    approvalInbox.set(snapshot)
    approvalBadgeText.set(approvalBadge(snapshot))
    return snapshot
  }

  const refreshUsage = async (refresh?: boolean): Promise<void> => {
    const client = activeClient
    if (!client?.isConnected || !isMethodAvailable('usage.get')) return
    const sessionId = store.activeSessionId() ?? undefined
    const generation = ++usageGeneration
    const next = await client.call('usage.get', {
      ...(sessionId ? { session_id: sessionId } : {}),
      ...(refresh ? { refresh: true } : {}),
    })
    if (activeClient !== client || generation !== usageGeneration || store.activeSessionId() !== (sessionId ?? null)) return
    batch(() => {
      usageSnapshot.set(next)
      usageSessionId.set(sessionId ?? null)
    })
    store.dispatch({
      type: 'usage.updated',
      quotaBuckets: Array.isArray(next.quota_buckets) ? next.quota_buckets : undefined,
      cacheTtlRemainingMs: next.cache_ttl_remaining_ms ?? null,
      observedAtMs: Date.now(),
    })
  }

  const refreshLifetimeUsage = async (): Promise<void> => {
    const client = activeClient
    const sessionId = store.activeSessionId()
    const generation = ++lifetimeGeneration
    if (!client?.isConnected || !sessionId || !isMethodAvailable('session.get')) {
      lifetimeUsage.set(null)
      return
    }
    // Keep the last reading while refreshing this session; hide stale data on any switch.
    if (lifetimeUsage()?.session_id !== sessionId) lifetimeUsage.set(null)
    const next = await client.call('session.get', {
      session_id: sessionId,
      include: 'lifetime_usage',
    })
    if (
      activeClient !== client ||
      generation !== lifetimeGeneration ||
      store.activeSessionId() !== sessionId
    )
      return
    const usage = next.lifetime_usage
    lifetimeUsage.set(
      usage?.session_id === sessionId &&
        usage.version === 1 &&
        usage.scope === 'session_and_descendants'
        ? usage
        : null,
    )
  }

  const refreshSystemHealth = async (): Promise<SystemHealthResponse | null> => {
    const client = activeClient
    if (!client?.isConnected || !isMethodAvailable('system.health')) return null
    const health = await client.call('system.health')
    if (activeClient !== client) return null
    systemHealth.set(health)
    return health
  }

  const refreshAutomations = async (): Promise<AutomationListResponse> => {
    const client = activeClient
    if (!client?.isConnected || !isMethodAvailable('automation.list')) {
      return { automations: [...automations()] }
    }
    const res = await client.call('automation.list')
    const list = Array.isArray(res.automations) ? res.automations : []
    if (activeClient === client) {
      automations.set(list)
    }
    return { automations: list }
  }

  const kickOffBackgroundBootstrap = (client: HarnessRpcClient): void => {
    if (activeClient !== client || !client.isConnected) return

    if (isMethodAvailable('features.get')) {
      void client
        .call('features.get', { scope: 'machine' })
        .then((res) => {
          if (activeClient === client) applyMachineFeaturesResponse(res)
        })
        .catch(() => undefined)
    }
    if (isMethodAvailable('usage.get')) {
      void refreshUsage().catch(() => undefined)
    }
    if (isMethodAvailable('system.health')) {
      void refreshSystemHealth().catch(() => undefined)
    }
    if (isMethodAvailable('decision.get')) {
      void client
        .call('decision.get')
        .then((settings) => {
          if (activeClient === client) decisionSettings.set(settings)
        })
        .catch(() => undefined)
    }
    if (isMethodAvailable('permission.inbox')) {
      void refreshApprovalInbox().catch(() => undefined)
    }
    if (isMethodAvailable('automation.list')) {
      void refreshAutomations().catch(() => undefined)
    }
  }

  const connectWithAuth = async (origin: string, auth: AuthState): Promise<void> => {
    if (auth.mode === 'unauthenticated') return
    disconnect()
    sessionRevisions = new SessionRevisions()

    const wsUrl = resolveRpcWsUrl(origin)
    const wsCtor: WsConstructor = options.WebSocketImpl ?? WebSocket

    const client = new HarnessRpcClient({
      url: wsUrl,
      WebSocketImpl: wsCtor,
      authProbe: () => probeAuthSession(origin),
      onStatusChange: (status, detail) => {
        if (activeClient !== client) return
        store.dispatch({ type: 'connection.status', status, error: detail ?? null })
      },
      onInitialized: (init) => {
        if (activeClient !== client) return
        resetDirectoryRefresh()
        recoveryPaused.set(false)
        store.dispatch({
          type: 'connection.initialized',
          serverInstanceId: init.server_instance_id,
          logEpoch: init.log_epoch,
          device: init.device,
          advertisedMethods: init.capabilities.methods,
        })
      },
      onCapabilityUnsupported: (method, err) => {
        if (activeClient !== client) return
        store.dispatch({ type: 'capability.unsupported', method, message: err.message })
      },
      onRecoveryPaused: () => {
        if (activeClient !== client) return
        recoveryPaused.set(true)
        store.dispatch({
          type: 'notice.push',
          message: 'Timeline recovery paused after repeated replay errors',
        })
      },
      onReconnect: async () => {
        if (activeClient !== client) return
        const directory = await client
          .call('session.list', { limit: SESSION_DIRECTORY_LIMIT })
          .catch(() => undefined)
        if (activeClient !== client) return
        if (directory) applyDirectory(directory)
        await client.feed.resubscribe()
        kickOffBackgroundBootstrap(client)
      },
      onNotification: (note) => handleNotification(client, note),
    })

    activeClient = client
    bootstrapping.set(true)
    try {
      await client.connect()
      if (activeClient !== client) return
      await bootstrapSessionSubscription(client, {
        applyDirectory,
        activeSession: () => store.activeSessionId(),
        onProviders: (items) => {
          if (activeClient === client) providers.set(items)
        },
        onTiers: (tierList, models) => {
          if (activeClient === client) {
            store.dispatch({ type: 'tiers.updated', tiers: tierList, availableModels: models })
          }
        },
        onCatalogSettled: (loaded) => {
          if (activeClient === client) catalogLoaded.set(loaded)
        },
        onError: (err) => {
          if (activeClient === client) {
            store.dispatch({ type: 'notice.push', message: rawError(err) })
          }
        },
      })
      kickOffBackgroundBootstrap(client)
    } finally {
      if (activeClient === client) {
        bootstrapping.set(false)
      }
    }
  }

  const disconnect = (): void => {
    const prev = activeClient
    activeClient = null
    resetDirectoryRefresh()
    lastDecisionWarmMs = Number.NEGATIVE_INFINITY
    if (prev) {
      prev.disconnect()
    }
    bootstrapping.set(false)
  }

  const start = async (originOverride?: string): Promise<AuthState> => {
    authError.set(null)
    const origin = resolveInitialServerOrigin(originOverride ?? options.origin)
    serverOrigin.set(origin)
    try {
      const auth = await ensureAuthenticated(origin, fetchImpl)
      authState.set(auth)
      if (auth.mode !== 'unauthenticated') {
        await connectWithAuth(origin, auth)
      }
      return auth
    } catch (err) {
      authError.set(rawError(err))
      throw err
    }
  }

  const pair = async (codeOrToken: string, label?: string): Promise<AuthState> => {
    authError.set(null)
    const origin = serverOrigin() || resolveInitialServerOrigin(options.origin)
    serverOrigin.set(origin)
    try {
      const auth = await pairWithCode(origin, codeOrToken, label, fetchImpl)
      authState.set(auth)
      await connectWithAuth(origin, auth)
      return auth
    } catch (err) {
      authError.set(rawError(err))
      throw err
    }
  }

  const switchServer = async (newOrigin: string): Promise<AuthState> => {
    disconnect()
    resetServerScopedCaches()
    return start(newOrigin)
  }

  const reconnect = async (): Promise<void> => {
    const auth = authState()
    const origin = serverOrigin()
    if (auth.mode === 'unauthenticated') {
      await start(origin || undefined)
      return
    }
    recoveryPaused.set(false)
    if (activeClient && !activeClient.isManuallyDisconnected) {
      activeClient.wake()
      return
    }
    await connectWithAuth(origin, auth)
  }

  const rebaseline = async (): Promise<void> => {
    if (!activeClient?.isConnected) return
    await activeClient.rebaselineTimeline()
  }

  const wake = (): void => {
    activeClient?.wake()
  }

  const selectSession = async (sessionId: string, title?: string): Promise<void> => {
    store.dispatch({ type: 'session.select', sessionId, title })
    const client = activeClient
    if (!client?.isConnected) return
    const raw = store.getRawSession(sessionId)
    if (raw?.archived) {
      const gen = ++archiveLoadGeneration
      await client.setTimelineSession(null)
      await readArchivedSession(
        client,
        sessionId,
        () =>
          activeClient === client &&
          archiveLoadGeneration === gen &&
          store.activeSessionId() === sessionId,
        (events) => {
          store.dispatch({ type: 'session.history_loaded', sessionId, events })
        },
      )
      return
    }
    await client.setTimelineSession(sessionId)
    if (isMethodAvailable('session.get')) {
      void getSessionDetails(sessionId).catch(() => undefined)
    }
  }

  const createSession = async (params: NewSession): Promise<string | undefined> => {
    const client = requireClient()
    const created = await client.mutate('session.create', params)
    const sid = created.session_id
    if (sid) {
      await selectSession(sid, params.title)
    }
    return sid
  }

  const updateSession = async (
    sessionId: string,
    patch: Record<string, unknown>,
  ): Promise<void> => {
    const client = requireClient()
    const observedSeq = store.getRawSession(sessionId)?.lastSeq ?? '0'
    const expected_seq = sessionRevisions.next(sessionId, observedSeq)
    const res = await client.mutate('session.update', {
      session_id: sessionId,
      expected_seq,
      patch,
    })
    if (res?.seq) {
      sessionRevisions.acknowledge(sessionId, res.seq)
    }
    store.applySessionPatch(sessionId, patch, res?.seq)
  }

  const deleteSession = async (sessionId: string): Promise<void> => {
    const client = requireClient()
    const wasActive = store.activeSessionId() === sessionId
    const observedSeq = store.getRawSession(sessionId)?.lastSeq ?? '0'
    const expected_seq = sessionRevisions.next(sessionId, observedSeq)
    await client.mutate('session.delete', {
      session_id: sessionId,
      expected_seq,
    })
    store.dispatch({ type: 'session.deleted', sessionId })
    batch(() => {
      subagentsBySession.update((prev) => omitSessionKey(prev, sessionId))
      teamBoardsBySession.update((prev) => omitSessionKey(prev, sessionId))
      if (lastRevertUndo()?.sessionId === sessionId) {
        lastRevertUndo.set(null)
      }
    })
    if (wasActive && activeClient === client && client.isConnected) {
      const nextActive = store.activeSessionId()
      if (nextActive) {
        await selectSession(nextActive).catch(() => undefined)
      } else {
        await client.setTimelineSession(null).catch(() => undefined)
      }
    }
  }

  const forkSession = async (
    sessionId?: string,
    fromSeq?: string,
    title?: string,
  ): Promise<string | undefined> => {
    const client = requireClient()
    const sid = sessionId ?? store.activeSessionId()
    if (!sid) throw new Error('No active session selected')
    const res = await client.mutate('session.fork', {
      session_id: sid,
      ...(fromSeq ? { from_seq: fromSeq } : {}),
      ...(title ? { title } : {}),
    })
    if (res?.session_id) {
      await selectSession(res.session_id, res.title ?? title)
      if (isMethodAvailable('session.list')) {
        void client
          .call('session.list', { limit: SESSION_DIRECTORY_LIMIT })
          .then((dir) => {
            if (activeClient === client) applyDirectory(dir)
          })
          .catch(() => undefined)
      }
    }
    return res?.session_id
  }

  const previewRevert = async (
    sessionId: string,
    beforeMessageId: string,
    mode: RevertMode,
  ): Promise<unknown> => {
    const client = requireClient()
    return client.call('session.revert.preview', {
      session_id: sessionId,
      before_message_id: beforeMessageId,
      mode,
    })
  }

  const revertSession = async (
    sessionId: string,
    mode: RevertMode,
    beforeMessageId?: string,
    undo?: boolean,
  ): Promise<RevertReply> => {
    const client = requireClient()
    const observedSeq = store.getRawSession(sessionId)?.lastSeq ?? '0'
    const expected_seq = sessionRevisions.next(sessionId, observedSeq)
    const params: RpcArgs<'session.revert'>[0] = {
      session_id: sessionId,
      expected_seq,
      mode,
      ...(beforeMessageId ? { before_message_id: beforeMessageId } : {}),
      ...(undo ? { undo: true } : {}),
    }
    const reply = await client.mutate('session.revert', params)
    if (!reply?.rejection) {
      lastRevertUndo.set(undo ? null : { sessionId })
    }
    return reply
  }

  const sendMessage = async (opts: SendMessageOptions): Promise<boolean> => {
    const client = requireClient()
    const sid = opts.sessionId ?? store.activeSessionId()
    if (!sid) throw new Error('No active session selected')
    sending.set(true)
    try {
      return await sendComposerDraft(
        client,
        {
          session_id: sid,
          text: opts.text,
          attachments: opts.attachments,
          delivery: opts.delivery ?? 'queue',
        },
        opts.onClear ?? (() => {}),
        undefined,
        opts.retry,
      )
    } finally {
      sending.set(false)
    }
  }

  const interruptTurn = async (
    sessionId?: string,
    runId?: string,
  ): Promise<{ status: 'requested' | 'already_terminal' }> => {
    const sid = sessionId ?? store.activeSessionId()
    if (!sid) throw new Error('No active session selected')
    const rid = runId ?? store.getRawSession(sid)?.activeRunId
    if (!rid) throw new Error('No active run to interrupt')
    return interruptTurnWeb(authState(), serverOrigin(), sid, rid, fetchImpl)
  }

  const cancelQueuedInput = async (sessionId: string,inputId:string):Promise<InputWithdrawal> =>
    withdrawInput(requireClient(),sessionId,inputId)

  const skipPrefetch = async (sessionId: string, callId: string): Promise<void> => {
    const client = requireClient()
    await client.mutate('prefetch.skip', {
      session_id: sessionId,
      call_id: callId,
    })
  }

  const togglePin = async (
    sessionId: string,
    targetKind: string,
    targetId: string,
    pinned: boolean,
  ): Promise<void> => {
    const client = requireClient()
    await client.mutate('pin.toggle', {
      session_id: sessionId,
      target_kind: targetKind,
      target_id: targetId,
      pinned,
    })
  }

  const searchHistory = async (
    sessionId: string,
    query: string,
    cursor?: string,
  ): Promise<HistorySearchResult> => {
    const client = requireClient()
    return client.call('history.search', {
      session_id: sessionId,
      query,
      limit: 20,
      ...(cursor ? { cursor } : {}),
    })
  }

  const getSessionDetails = async (
    sessionId: string,
    includeTower?: boolean,
  ): Promise<{
    summary?: { subagent_count?: number }
    tower_summary?: unknown
    view_revision: string
  }> => {
    const client = requireClient()
    const res = await client.call('session.get', {
      session_id: sessionId,
      ...(includeTower ? { include: 'tower' as const } : {}),
    })
    const constraintView = readConstraintView(res)
    const metaPatch: Record<string, unknown> = {}
    if (typeof res?.summary?.subagent_count === 'number') {
      metaPatch.subagent_count = res.summary.subagent_count
    }
    if (constraintView !== undefined) {
      metaPatch.has_session_constraint = Boolean(constraintView.constraint)
    }
    if (Object.keys(metaPatch).length > 0) {
      store.applySessionPatch(sessionId, metaPatch)
    }
    return res
  }

  const uploadAttachment = (
    sessionId: string,
    file: AttachmentUploadInput,
  ): Promise<UploadedAttachment> => {
    return uploadAttachmentWeb(authState(), serverOrigin(), sessionId, file, { fetchImpl })
  }

  const replyPermission = async (
    permissionId: string,
    decision: PermissionDecision,
    rule?: PermissionRule,
  ): Promise<void> => {
    const client = requireClient()
    try {
      await client.mutate('permission.reply', {
        permission_id: permissionId,
        decision,
        ...(rule ? { rule } : {}),
      })
    } catch (err) {
      if (
        err instanceof RpcError &&
        (err.codeName === 'PERMISSION_EXPIRED' || err.code === -32004)
      ) {
        store.dispatch({ type: 'permission.expired', permissionId })
        return
      }
      throw err
    }
  }

  const loadOlderHistory = async (sessionId?: string): Promise<boolean> => {
    const client = activeClient
    if (!client?.isConnected) return false
    const sid = sessionId ?? store.activeSessionId()
    if (!sid) return false
    const before = store.getRawSession(sid)?.historyBeforeSeq
    if (!before) return false
    const page = await readOlderTimeline(
      client,
      sid,
      before,
      () => activeClient === client && client.isConnected,
    )
    if (!page) return false
    store.dispatch({
      type: 'session.history_prepended',
      sessionId: sid,
      before,
      events: page.events,
      earlier: page.earlier,
    })
    return true
  }

  const loadDeferredToolContent = async (sessionId: string, seq: string): Promise<void> => {
    const client = activeClient
    if (!client?.isConnected) return
    const fields = await readToolContent(client, sessionId, seq)
    store.dispatch({ type: 'tool.content.loaded', sessionId, seq, fields })
  }

  const loadDeferredMessageContent = async (
    sessionId: string,
    messageId: string,
    field: 'text' | 'reasoning',
  ): Promise<void> => {
    const client = activeClient
    if (!client?.isConnected) return
    const text = await readMessageContent(client, sessionId, messageId, field)
    store.dispatch({ type: 'message.content.loaded', sessionId, messageId, text, field })
  }

  const refreshJobsAndDaemons = async (sessionId?: string): Promise<void> => {
    const client = activeClient
    if (!client?.isConnected) return
    const sid = sessionId ?? store.activeSessionId() ?? undefined
    const workspaceId = sid ? store.getRawSession(sid)?.workspaceId : undefined

    const [jobsRes, daemonsRes] = await Promise.allSettled([
      isMethodAvailable('job.list')
        ? client.call('job.list', {
            ...(sid ? { session_id: sid } : {}),
            include_finished: true,
            limit: 50,
          })
        : Promise.resolve(null),
      isMethodAvailable('daemon.list')
        ? client.call('daemon.list', {
            ...(sid ? { session_id: sid } : {}),
            ...(workspaceId ? { workspace_id: workspaceId } : {}),
          })
        : Promise.resolve(null),
    ])
    if (activeClient !== client) return

    batch(() => {
      if (jobsRes.status === 'fulfilled' && jobsRes.value !== null) {
        jobs.set(Array.isArray(jobsRes.value.jobs) ? jobsRes.value.jobs : [])
      }
      if (daemonsRes.status === 'fulfilled' && daemonsRes.value !== null) {
        daemons.set(Array.isArray(daemonsRes.value.daemons) ? daemonsRes.value.daemons : [])
      }
    })
  }

  const cancelJob = async (jobId: string, sessionId?: string): Promise<void> => {
    const client = requireClient()
    const sid = sessionId ?? store.activeSessionId() ?? undefined
    await client.mutate('job.cancel', {
      job_id: jobId,
      ...(sid ? { session_id: sid } : {}),
    })
    await refreshJobsAndDaemons(sid).catch(() => undefined)
  }

  const controlDaemon = async (
    daemonId: string,
    action: 'start' | 'stop' | 'restart' | 'logs',
    sessionId?: string,
  ): Promise<DaemonControlResponse> => {
    const client = requireClient()
    const sid = sessionId ?? store.activeSessionId() ?? undefined
    const matching = daemons().find((d) => d.daemon_id === daemonId)
    const resolvedSessionId = sid ?? matching?.session_id
    const res = await client.mutate('daemon.control', {
      daemon_id: daemonId,
      action,
      ...(resolvedSessionId ? { session_id: resolvedSessionId } : {}),
      ...(matching?.workspace_id ? { workspace_id: matching.workspace_id } : {}),
      ...(action === 'logs' ? { tail_lines: 80 } : {}),
    })
    if (action !== 'logs') {
      void refreshJobsAndDaemons(resolvedSessionId).catch(() => undefined)
    }
    return res
  }

  const loadSubagents = async (
    sessionId: string,
    includeTeamBoard?: boolean,
  ): Promise<{ items: SubagentItem[]; team_board?: TeamBoard }> => {
    const client = requireClient()
    const res = await client.call('session.subagents', {
      session_id: sessionId,
      limit: 200,
      ...(includeTeamBoard ? { include_team_board: true as const } : {}),
    })
    const items = Array.isArray(res.items) ? res.items : []
    if (activeClient === client) {
      batch(() => {
        subagentsBySession.update((prev) => ({ ...prev, [sessionId]: items }))
        if (includeTeamBoard || res.team_board !== undefined) {
          teamBoardsBySession.update((prev) => ({ ...prev, [sessionId]: res.team_board }))
        }
        store.applySessionPatch(sessionId, { subagent_count: items.length })
      })
    }
    return res.team_board !== undefined ? { items, team_board: res.team_board } : { items }
  }

  const stopSubagent = async (sessionId: string, subagentId: string): Promise<void> => {
    const client = requireClient()
    await client.call('session.subagent_stop', {
      session_id: sessionId,
      subagent_id: subagentId,
    })
    void loadSubagents(sessionId, teamBoardsBySession()[sessionId] !== undefined).catch(
      () => undefined,
    )
  }

  const loadChildSessionEvents = async (childSessionId: string): Promise<DurableEvent[]> => {
    const client = requireClient()
    return readSessionEventsNewestFirst(
      client,
      childSessionId,
      () => activeClient === client && client.isConnected,
      { view: 'child' },
    )
  }

  const updateLedger = async (
    params: RpcArgs<'ledger.update'>[0],
  ): Promise<LedgerUpdateResponse> => {
    const client = requireClient()
    return client.mutate('ledger.update', params)
  }

  const readLedgerEvidence = async (address: EvidenceAddress): Promise<unknown> => {
    const client = requireClient()
    return client.call('ledger.evidence', address)
  }

  const saveAutomation = async (automation: AutomationInput): Promise<AutomationSaveResponse> => {
    const client = requireClient()
    const res = await client.mutate('automation.save', { automation })
    await refreshAutomations().catch(() => undefined)
    return res
  }

  const deleteAutomation = async (id: string): Promise<void> => {
    const client = requireClient()
    await client.mutate('automation.delete', { id })
    await refreshAutomations().catch(() => undefined)
  }

  const runAutomation = async (id: string): Promise<AutomationRunResponse> => {
    const client = requireClient()
    const res = await client.mutate('automation.run', { id })
    if (isMethodAvailable('session.list')) {
      void client
        .call('session.list', { limit: SESSION_DIRECTORY_LIMIT })
        .then((dir) => {
          if (activeClient === client) applyDirectory(dir)
        })
        .catch(() => undefined)
    }
    void refreshAutomations().catch(() => undefined)
    return res
  }

  const loadRunReceipt = async (sessionId: string, runId: string): Promise<RunReceipt> => {
    const client = requireClient()
    return client.call('usage.receipt', { session_id: sessionId, run_id: runId })
  }

  const warmDecision = (): void => {
    const client = activeClient
    if (!client?.isConnected || !isMethodAvailable('decision.warm')) return
    const now = Date.now()
    if (now - lastDecisionWarmMs < DECISION_WARM_INTERVAL_MS) return
    lastDecisionWarmMs = now
    void client.call('decision.warm').catch(() => undefined)
  }

  const refreshProviders = async (): Promise<void> => {
    const client = activeClient
    if (!client?.isConnected) return
    await refreshProviderCatalog(client, {
      onProviders: (items) => {
        if (activeClient === client) providers.set(items)
      },
      onTiers: (tierList, models) => {
        if (activeClient === client) {
          store.dispatch({ type: 'tiers.updated', tiers: tierList, availableModels: models })
        }
      },
      onCatalogSettled: (loaded) => {
        if (activeClient === client) catalogLoaded.set(loaded)
      },
    })
  }

  const checkProvider = async (providerId: string): Promise<void> => {
    const client = requireClient()
    await client.call('provider.check', { provider_id: providerId })
    await refreshProviders().catch(() => undefined)
  }

  const saveProvider = async (provider: ProviderSave): Promise<void> => {
    const client = requireClient()
    await client.call('provider.save', { provider })
    await refreshProviders().catch(() => undefined)
  }

  const deleteProvider = async (
    providerId: string,
    force: boolean,
  ): Promise<ProviderDeleteResult> => {
    const client = requireClient()
    const res = await client.call('provider.delete', { provider_id: providerId, force })
    if (res.deleted) {
      await refreshProviders().catch(() => undefined)
    }
    return res
  }

  const setProviderContextWindow = async (
    providerId: string,
    contextWindow: number | null,
  ): Promise<void> => {
    const client = requireClient()
    await client.call('provider.set_context_window', {
      provider_id: providerId,
      context_window: contextWindow,
    })
    await refreshProviders().catch(() => undefined)
    await refreshUsage().catch(() => undefined)
  }

  const listModels = async (): Promise<ModelListResponse> => {
    const client = requireClient()
    const res = await client.call('model.list', { include_disabled: true })
    if (activeClient === client) {
      if (typeof res.global_context_window === 'number') {
        globalContextWindow.set(res.global_context_window)
      }
      if (typeof res.global_max_output_tokens === 'number') {
        globalMaxOutputTokens.set(res.global_max_output_tokens)
      }
    }
    return res
  }

  const setModelEnabled = async (params: RpcArgs<'model.set_enabled'>[0]): Promise<void> => {
    const client = requireClient()
    await client.call('model.set_enabled', params)
    await refreshProviders().catch(() => undefined)
  }

  const listProjectTiers = async (workspaceId: string): Promise<TierBindingInfo[]> => {
    const client = requireClient()
    const res = await client.call('tier.list', { workspace_id: workspaceId })
    return res.project_tiers ?? []
  }

  const saveTier = async (params: RpcArgs<'tier.set'>[0]): Promise<void> => {
    const client = requireClient()
    await client.mutate('tier.set', params)
    if (params.scope === 'machine') {
      const nextBinding: TierBindingInfo = {
        tier: params.tier,
        primary: params.primary,
        fallback: params.fallback,
      }
      const existing = store.tiers()
      const hasTier = existing.some((item) => item.tier === params.tier)
      const nextTiers = hasTier
        ? existing.map((item) => (item.tier === params.tier ? nextBinding : item))
        : [...existing, nextBinding]
      store.dispatch({ type: 'tiers.updated', tiers: nextTiers })
    }
  }

  const loadFeatures = async (
    scope: 'machine' | 'session',
    id?: string,
  ): Promise<RpcResult<'features.get'>> => {
    const client = requireClient()
    if (scope === 'session') {
      const targetId = id ?? store.activeSessionId()
      if (!targetId) throw new Error('Session id is required to load session features')
      return client.call('features.get', { scope: 'session', id: targetId })
    }
    const res = await client.call('features.get', { scope: 'machine' })
    if (activeClient === client) {
      applyMachineFeaturesResponse(res)
    }
    return res
  }

  const applySavedMachineFeatures = (
    params: Extract<RpcArgs<'features.set'>[0], { scope: 'machine' }>,
  ): void => {
    if (params.ultra_default_tiers !== undefined) {
      ultraDefaultTiers.set(params.ultra_default_tiers)
    }
    if (params.global_context_window !== undefined) {
      globalContextWindow.set(params.global_context_window ?? DEFAULT_GLOBAL_CONTEXT_WINDOW)
    }
    if (params.default_max_output_tokens !== undefined) {
      globalMaxOutputTokens.set(params.default_max_output_tokens)
    }
    if (params.preset !== undefined) {
      const base = PRESET_FEATURES[params.preset]
      const merged = params.patch ? { ...base, ...params.patch } : { ...base }
      store.dispatch({
        type: 'features.updated',
        features: merged,
        activePreset: params.patch ? undefined : params.preset,
      })
    } else if (params.patch !== undefined) {
      store.dispatch({
        type: 'features.updated',
        features: { ...store.features(), ...params.patch },
      })
    }
  }

  const saveFeatures = async (params: RpcArgs<'features.set'>[0]): Promise<void> => {
    const client = requireClient()
    await client.mutate('features.set', params)
    if (params.scope === 'machine') {
      batch(() => applySavedMachineFeatures(params))
    }
  }

  const loadClaudeChannel = async (): Promise<ClaudeChannel> => {
    const client = requireClient()
    return (await client.call('claude.channel.get')).channel
  }

  const saveClaudeChannel = async (channel: ClaudeChannel): Promise<ClaudeChannel> => {
    const client = requireClient()
    const saved = await client.call('claude.channel.set', { channel })
    void refreshProviders().catch(() => undefined)
    return saved.channel
  }

  const loadCacheKeepalive = async (): Promise<CacheKeepaliveConfig> => {
    const client = requireClient()
    const { config } = await client.call('cache.keepalive.get')
    if (activeClient === client) cacheKeepalive.set(config)
    return config
  }

  const saveCacheKeepalive = async (
    config: CacheKeepaliveConfig,
  ): Promise<CacheKeepaliveConfig> => {
    const client = requireClient()
    const { config: saved } = await client.call('cache.keepalive.set', { config })
    if (activeClient === client) cacheKeepalive.set(saved)
    return saved
  }

  const loadQuotaAutomation = async (): Promise<QuotaAutomationConfig> => {
    const client = requireClient()
    return (await client.call('quota.automation.get')).config
  }

  const saveQuotaAutomation = async (
    config: QuotaAutomationConfig,
  ): Promise<QuotaAutomationConfig> => {
    const client = requireClient()
    return (await client.call('quota.automation.set', { config })).config
  }

  const loadMcp = async (): Promise<McpStateResponse> => {
    const client = requireClient()
    return client.call('mcp.get')
  }

  const saveMcp = async (config: McpConfig): Promise<McpStateResponse> => {
    const client = requireClient()
    return client.call('mcp.set', { config })
  }

  const reconnectMcp = async (server?: string): Promise<McpStateResponse> => {
    const client = requireClient()
    return client.call('mcp.reconnect', server ? { server } : {})
  }

  const loadDecision = async (): Promise<DecisionSettings> => {
    const client = requireClient()
    const settings = await client.call('decision.get')
    if (activeClient === client) decisionSettings.set(settings)
    return settings
  }

  const saveDecision = async (
    config: Partial<DecisionSettings>,
    apiKey?: string,
  ): Promise<DecisionSettings> => {
    const client = requireClient()
    const settings = await client.call('decision.set', {
      config,
      ...(apiKey !== undefined ? { api_key: apiKey } : {}),
    })
    if (activeClient === client) decisionSettings.set(settings)
    return settings
  }

  const deleteDecisionKey = async (keyId: string): Promise<DecisionSettings> => {
    const client = requireClient()
    const settings = await client.call('decision.key.delete', { key_id: keyId })
    if (activeClient === client) decisionSettings.set(settings)
    return settings
  }

  const accountAction = async (
    method: AccountMethod,
    params?: Record<string, unknown>,
  ): Promise<Record<string, unknown>> => {
    const client = requireClient()
    return client.call(method, params)
  }

  const listDevices = async (): Promise<DeviceRow[]> => {
    const client = requireClient()
    const res = await client.call('device.list')
    return Array.isArray(res?.items) ? res.items : []
  }

  const createPair = async (
    label: string,
    scopes: string[],
    ttlSeconds = 120,
  ): Promise<PairInfo> => {
    const client = requireClient()
    return client.mutate('device.pair.create', {
      label,
      scopes,
      ttl_seconds: ttlSeconds,
    })
  }

  const revokeDevice = async (deviceId: string): Promise<void> => {
    const client = requireClient()
    await client.mutate('device.revoke', { device_id: deviceId })
  }

  const logout = async (): Promise<void> => {
    const currentAuth = authState()
    const origin = serverOrigin()
    await logoutWeb(currentAuth, origin, fetchImpl)
    disconnect()
    authState.set({ mode: 'unauthenticated' })
    resetServerScopedCaches()
  }

  return {
    store,
    isWeb,
    serverOrigin,
    authState,
    authError,
    bootstrapping,
    recoveryPaused,
    providers,
    catalogLoaded,
    approvalInbox,
    approvalBadgeText,
    sending,
    systemHealth,
    usageSnapshot: () => usageSessionId() === store.activeSessionId() ? usageSnapshot() : null,
    lifetimeUsage: () => {
      const usage = lifetimeUsage()
      return usage?.session_id === store.activeSessionId() ? usage : null
    },
    cacheKeepalive,
    decisionSettings,
    ultraDefaultTiers,
    globalContextWindow,
    globalMaxOutputTokens,
    automations,
    jobs,
    daemons,
    subagentsBySession,
    teamBoardsBySession,
    lastRevertUndo,
    client: () => activeClient,
    onLiveEvent,
    start,
    pair,
    switchServer,
    disconnect,
    reconnect,
    rebaseline,
    wake,
    canCall,
    canManage,
    selectSession,
    createSession,
    updateSession,
    deleteSession,
    forkSession,
    previewRevert,
    revertSession,
    sendMessage,
    interruptTurn,
    cancelQueuedInput,
    skipPrefetch,
    togglePin,
    searchHistory,
    getSessionDetails,
    uploadAttachment,
    replyPermission,
    loadOlderHistory,
    loadDeferredToolContent,
    loadDeferredMessageContent,
    refreshApprovalInbox,
    refreshJobsAndDaemons,
    cancelJob,
    controlDaemon,
    loadSubagents,
    stopSubagent,
    loadChildSessionEvents,
    updateLedger,
    readLedgerEvidence,
    refreshAutomations,
    saveAutomation,
    deleteAutomation,
    runAutomation,
    refreshUsage,
    refreshLifetimeUsage,
    refreshSystemHealth,
    loadRunReceipt,
    warmDecision,
    refreshProviders,
    checkProvider,
    saveProvider,
    deleteProvider,
    setProviderContextWindow,
    listModels,
    setModelEnabled,
    listProjectTiers,
    saveTier,
    loadFeatures,
    saveFeatures,
    loadClaudeChannel,
    saveClaudeChannel,
    loadCacheKeepalive,
    saveCacheKeepalive,
    loadQuotaAutomation,
    saveQuotaAutomation,
    loadMcp,
    saveMcp,
    reconnectMcp,
    loadDecision,
    saveDecision,
    deleteDecisionKey,
    accountAction,
    listDevices,
    createPair,
    revokeDevice,
    logout,
  }
}
