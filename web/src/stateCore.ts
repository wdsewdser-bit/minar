import type { AssembledBaseline } from "./rpcCore.ts";
import { detectPreset, normalizeFeatures } from "./settingsCore.ts";
import { compareDecimal } from "./state/cache.ts";
import {
  blockerSummary,
  canApplyContextUsage,
  createEmptySession,
  pushNotice,
  safetyBlockReason,
  sortSessions,
} from "./state/selectors.ts";
import type {
  AppState,
  ContextUsage,
  DeviceScope,
  DurableEvent,
  FeaturePreset,
  HarnessFeatures,
  JobNotification,
  LiveBlock,
  ModelPoolItem,
  PermissionRule,
  QuotaBucketStatus,
  SessionDirectoryItem,
  SessionLiveBlock,
  SessionView,
  StreamDelta,
  Tier,
  TierBindingInfo,
  TimelineMessage,
  WorkspaceInfo,
} from "./types.ts";

export {
  type AppendCacheEntry,
  compareDecimal,
  createTurnAuxScanner,
  createWeakAppendCache,
  orderedTurnParts,
  runAppendCache,
  runWeakAppendCache,
  type WeakAppendCache,
} from "./state/cache.ts";
export {
  backendNotices,
  backgroundJobsFromEvents,
  blockerSummary,
  buildCreateSessionParams,
  canApplyContextUsage,
  createDefaultQuotaBuckets,
  createEmptySession,
  createInitialState,
  currentQuotaBuckets,
  eventNoticeMessage,
  INFO_PROVIDER_CODES,
  isMethodUnsupported,
  latestLiveBlockSeq,
  NOTICE_LIMIT,
  partitionSessions,
  runPhaseLabel,
  SAFETY_RETRY_CODES,
  safetyBlockReason,
  sessionSortAtMs,
  shortWorkspaceLabel,
  sortSessions,
  workspaceOptionLabel,
} from "./state/selectors.ts";

function jobNotification(data: Record<string, unknown>): JobNotification | undefined {
  return data.role === "system_notification" && typeof data.notification === "object" && data.notification !== null
    ? (data.notification as JobNotification)
    : undefined;
}

function markRunResult(
  messages: TimelineMessage[],
  runId: string | undefined,
  status: string,
  reason?: string,
): TimelineMessage[] {
  if (runId === undefined) return messages;
  const hasReply = messages.some((m) => m.run_id === runId && m.role === "assistant" && m.text.trim().length > 0);
  if (status === "failed" && (blockerSummary(reason) || safetyBlockReason(reason))) {
    return messages.map((m) => (m.run_id === runId ? { ...m, status: undefined, failureReason: undefined } : m));
  }
  const failed = status === "failed" || status === "uncertain";
  let lastMessage: TimelineMessage | undefined;
  let lastUser: TimelineMessage | undefined;
  if (failed) {
    for (const m of messages) {
      if (m.run_id !== runId || m.role === "system_notification" || !m.finalized) continue;
      if (!lastMessage || compareDecimal(m.seq ?? "0", lastMessage.seq ?? "0") >= 0) lastMessage = m;
      if (m.role === "user" && (!lastUser || compareDecimal(m.seq ?? "0", lastUser.seq ?? "0") >= 0)) lastUser = m;
    }
  }
  const failureMessage = hasReply ? lastMessage : (lastUser ?? lastMessage);
  return messages.map((m) => {
    if (m.run_id !== runId) return m;
    if (failed && m !== failureMessage) {
      if (m.status === undefined && m.failureReason === undefined) return m;
      return { ...m, status: undefined, failureReason: undefined };
    }
    const messageStatus = failed
      ? status === "failed" && hasReply
        ? "partial"
        : status
      : m.role === "user" && hasReply
        ? undefined
        : status;
    return { ...m, status: messageStatus, failureReason: reason };
  });
}

export type StateAction =
  | {
      type: "connection.status";
      status: "disconnected" | "connecting" | "connected" | "error";
      error?: string | null;
    }
  | {
      type: "connection.initialized";
      serverInstanceId: string;
      logEpoch: string;
      device: { id: string; scopes: DeviceScope[] };
      advertisedMethods: string[];
    }
  | { type: "baseline.commit"; baseline: AssembledBaseline; logEpoch: string; keepHome?: boolean }
  | { type: "event.received"; event: DurableEvent; keepHome?: boolean }
  | { type: "session.history_prepended"; sessionId: string; before: string; events: DurableEvent[]; earlier?: string }
  | { type: "tool.content.loaded"; sessionId: string; seq: string; fields: Record<string, unknown> }
  | { type: "message.content.loaded"; sessionId: string; messageId: string; text: string; field?: "text" | "reasoning" }
  | { type: "stream.delta"; delta: StreamDelta }
  | { type: "stream.snapshot"; block: LiveBlock }
  | { type: "session.select"; sessionId: string; title?: string }
  | { type: "session.history_loaded"; sessionId: string; events: DurableEvent[] }
  | {
      type: "session.directory_synced";
      items: SessionDirectoryItem[];
      workspaces?: WorkspaceInfo[];
      openedArchive?: string | null;
      keepHome?: boolean;
    }
  | { type: "session.deleted"; sessionId: string }
  | { type: "capability.unsupported"; method: string; message?: string }
  | {
      type: "features.updated";
      features: HarnessFeatures;
      activePreset?: FeaturePreset | null;
    }
  | {
      type: "tiers.updated";
      tiers: TierBindingInfo[];
      availableModels?: ModelPoolItem[];
    }
  | {
      type: "usage.updated";
      quotaBuckets?: QuotaBucketStatus[];
      cacheTtlRemainingMs?: number | null;
      observedAtMs?: number;
    }
  | { type: "permission.expired"; permissionId: string }
  | { type: "notice.push"; message: string }
  | { type: "notice.clear"; index: number };

function insertSortedEvent(events: DurableEvent[], evt: DurableEvent): DurableEvent[] {
  if (events.length === 0 || compareDecimal(events[events.length - 1].gseq, evt.gseq) <= 0) {
    events.push(evt);
    return events;
  }
  const next = [...events, evt];
  next.sort((a, b) => compareDecimal(a.gseq, b.gseq));
  return next;
}

function upsertMessage(messages: TimelineMessage[], msg: TimelineMessage): TimelineMessage[] {
  const idx = messages.findIndex((m) => m.message_id === msg.message_id);
  if (idx === -1) return [...messages, msg];
  const next = [...messages];
  next[idx] = { ...next[idx], ...msg };
  if (msg.role === "system_notification") next[idx].notification ??= messages[idx].notification;
  return next;
}

function freshReplaySession(sid: string, previous?: SessionView): SessionView {
  return {
    ...createEmptySession(sid, previous?.title),
    workspaceId: previous?.workspaceId,
    workspacePath: previous?.workspacePath,
    origin: previous?.origin,
    ultra: previous?.ultra,
    ultraSeq: previous?.ultraSeq,
  };
}

function applyUltra(session: SessionView, value: unknown, seq?: string): SessionView {
  if (typeof value !== "boolean" || compareDecimal(seq ?? "0", session.ultraSeq ?? "0") < 0) return session;
  return { ...session, ultra: value, ultraSeq: seq };
}

function humanInputId(event: DurableEvent): string | undefined {
  if (event.type !== "input.enqueued" || event.data.role === "system_notification") return undefined;
  return String(event.data.message_id ?? event.data.input_id ?? "") || undefined;
}

/** 哪些通知消息开出的回合有可见产出（文字、思考或工具调用）/ Notification messages whose run produced visible output. */
function notificationTurnsWithOutput(events: readonly DurableEvent[]): Set<string> {
  const byInput = new Map<string, string>();
  const byRun = new Map<string, string>();
  const out = new Set<string>();
  let openRun: string | undefined;
  for (const event of events) {
    const d = event.data;
    if (event.type === "input.enqueued") {
      if (d.role === "system_notification" && typeof d.input_id === "string")
        byInput.set(d.input_id, String(d.message_id ?? d.input_id));
    } else if (event.type === "run.started") {
      openRun = event.run_id ?? undefined;
      const owner = (Array.isArray(d.input_ids) ? d.input_ids : []).map((id) => byInput.get(String(id))).find(Boolean);
      if (owner && openRun) byRun.set(openRun, owner);
    } else if (event.type === "run.finished") {
      if (event.run_id === openRun) openRun = undefined;
    } else if (
      event.type === "message.part" ||
      (event.type === "tool.state" && !String(d.call_id ?? "").startsWith("prefetch"))
    ) {
      // 工具事件不带回合号，算在当时开着的回合上 / Tool events carry no run id; they count for the open run.
      const owner = byRun.get(event.run_id ?? openRun ?? "");
      if (owner) out.add(owner);
    }
  }
  return out;
}

function carriesMessageText(event: DurableEvent): boolean {
  return event.type === "message.finalized" || event.type === "input.enqueued";
}

interface LoadedFinalizedContent {
  text?: string;
  reasoning?: string;
}

function loadedFinalizedText(previous: SessionView | undefined): Map<string, LoadedFinalizedContent> {
  const loaded = new Map<string, LoadedFinalizedContent>();
  for (const event of previous?.events ?? []) {
    const entry: LoadedFinalizedContent = {};
    if (carriesMessageText(event) && event.data.content_deferred === false && typeof event.data.text === "string") {
      entry.text = event.data.text;
    }
    if (
      event.type === "message.finalized" &&
      event.data.reasoning_deferred === false &&
      typeof event.data.reasoning === "string"
    ) {
      entry.reasoning = event.data.reasoning;
    }
    if (entry.text !== undefined || entry.reasoning !== undefined) {
      loaded.set(event.event_id, entry);
    }
  }
  return loaded;
}

function hydrateReplayEvent(event: DurableEvent, loaded?: Map<string, LoadedFinalizedContent>): DurableEvent {
  const entry = loaded?.get(event.event_id);
  if (!entry) return event;
  let nextData: Record<string, unknown> | undefined;
  if (carriesMessageText(event) && event.data.content_deferred === true && entry.text !== undefined) {
    nextData = { ...(nextData ?? event.data), text: entry.text, content_deferred: false };
  }
  if (event.type === "message.finalized" && event.data.reasoning_deferred === true && entry.reasoning !== undefined) {
    nextData = { ...(nextData ?? event.data), reasoning: entry.reasoning, reasoning_deferred: false };
  }
  return nextData ? { ...event, data: nextData } : event;
}

function partStart(event: DurableEvent): string {
  const from = event.type === "message.part" ? event.data?.coalesced_from_gseq : undefined;
  return typeof from === "string" ? from : event.gseq;
}

/** Legacy aggregate deltas can cross a cached range without enough bytes to slice it. */
export function needsPartBaseline(session: SessionView | undefined, evt: DurableEvent): boolean {
  const from = partStart(evt);
  if (!session || from === evt.gseq) return false;
  return session.events.some((old) => {
    if (old.type !== "message.part" || old.data.message_id !== evt.data.message_id) return false;
    const start = partStart(old);
    if (compareDecimal(old.gseq, from) < 0 || compareDecimal(start, evt.gseq) > 0) return false;
    const startOrder = compareDecimal(start, from);
    const endOrder = compareDecimal(old.gseq, evt.gseq);
    return (startOrder < 0 && endOrder < 0) || (startOrder > 0 && endOrder > 0);
  });
}

function applyEventToSession(session: SessionView, evt: DurableEvent): SessionView {
  let held = session.events;
  const packed = evt.type === "message.part" && partStart(evt) !== evt.gseq;
  if (!packed && (session.seenGseqs[evt.gseq] || session.seenEventIds[evt.event_id])) return session;
  const from = partStart(evt);
  const last = held.at(-1);
  if (evt.type === "message.part" && last && compareDecimal(last.gseq, from) >= 0) {
    let lo = 0;
    let hi = held.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (compareDecimal(held[mid].gseq, from) < 0) lo = mid + 1;
      else hi = mid;
    }
    const replace = new Set<DurableEvent>();
    for (let i = lo; i < held.length; ++i) {
      const old = held[i];
      const start = partStart(old);
      if (compareDecimal(start, evt.gseq) > 0) break;
      if (old.type !== "message.part" || old.data.message_id !== evt.data.message_id) continue;
      // A raw retry can be inside a held baseline range even without a seen ID.
      if (compareDecimal(start, from) <= 0 && compareDecimal(old.gseq, evt.gseq) >= 0) return session;
      // Tail/resume send original envelopes, so only legacy aggregate inputs
      // can cross an existing range. Do not discard text outside such an input.
      if (compareDecimal(start, from) < 0 || compareDecimal(old.gseq, evt.gseq) > 0) return session;
      replace.add(old);
    }
    if (replace.size) held = held.filter((e) => !replace.has(e));
  }

  // The log and its dedupe indexes are owned by the reducer. Appending keeps
  // their identity; replacements and out-of-order inserts get a new log.
  const size = held.length;
  const events = insertSortedEvent(held, evt);
  try {
    const next = projectEvent(session, events, evt);
    session.seenGseqs[evt.gseq] = true;
    session.seenEventIds[evt.event_id] = true;
    return next;
  } catch (error) {
    if (events === held) held.length = size;
    throw error;
  }
}

function projectEvent(session: SessionView, events: DurableEvent[], evt: DurableEvent): SessionView {
  let next: SessionView = {
    ...session,
    events,
    lastActivityAtMs: Math.max(session.lastActivityAtMs ?? 0, evt.at_ms),
    lastUserAtMs:
      evt.type === "input.enqueued" && (evt.data?.role ?? "user") === "user"
        ? Math.max(session.lastUserAtMs ?? 0, evt.at_ms)
        : session.lastUserAtMs,
    lastEventGseq: compareDecimal(evt.gseq, session.lastEventGseq ?? "0") > 0 ? evt.gseq : session.lastEventGseq,
    lastSeq: compareDecimal(evt.seq, session.lastSeq) > 0 ? evt.seq : session.lastSeq,
  };

  const d = evt.data ?? {};

  switch (evt.type) {
    case "session.created": {
      const quota = (d.features as Partial<HarnessFeatures> | undefined)?.enable_turn_quota;
      if (typeof quota === "boolean") next.turnQuotaEnabled = quota;
      next = {
        ...next,
        workspaceId: typeof d.workspace_id === "string" && d.workspace_id ? d.workspace_id : next.workspaceId,
        workspacePath: typeof d.workspace_path === "string" && d.workspace_path ? d.workspace_path : next.workspacePath,
        title: typeof d.title === "string" && d.title ? d.title : next.title,
        origin: typeof d.origin === "string" ? d.origin : next.origin,
        auto_tier_selection: d.auto_tier_selection as SessionView["auto_tier_selection"],
        baseline_tier: (d.baseline_tier as Tier) ?? next.baseline_tier,
        active_tier: (d.active_tier as Tier) ?? next.active_tier,
        model: typeof d.model === "string" ? d.model : next.model,
        explicit_model: typeof d.explicit_model === "string" ? d.explicit_model : null,
        thinking: d.thinking as SessionView["thinking"],
        policyId: typeof d.policy_id === "string" ? d.policy_id : "default",
      };
      next = applyUltra(next, d.ultra, evt.seq);
      break;
    }
    case "session.changed": {
      const patch = (d.patch as Record<string, unknown>) ?? {};
      const quota = (patch.features as Partial<HarnessFeatures> | undefined)?.enable_turn_quota;
      if (typeof quota === "boolean") next.turnQuotaEnabled = quota;
      next = {
        ...next,
        title: typeof patch.title === "string" ? patch.title : next.title,
        archived: typeof patch.archived === "boolean" ? patch.archived : next.archived,
        explicit_model:
          patch.explicit_model !== undefined ? (patch.explicit_model as string | null) : next.explicit_model,
        thinking: patch.thinking !== undefined ? (patch.thinking as SessionView["thinking"]) : next.thinking,
        policyId: typeof patch.policy_id === "string" ? patch.policy_id : next.policyId,
        auto_tier_selection:
          (patch.auto_tier_selection as SessionView["auto_tier_selection"]) ?? next.auto_tier_selection,
        baseline_tier: (patch.baseline_tier as Tier) ?? next.baseline_tier,
        active_tier: (patch.active_tier as Tier) ?? (patch.baseline_tier as Tier) ?? next.active_tier,
      };
      if (typeof next.explicit_model === "string" && typeof next.thinking === "string")
        next = { ...next, thinkingByModel: { ...next.thinkingByModel, [next.explicit_model]: next.thinking } };
      next = applyUltra(next, patch.ultra, evt.seq);
      break;
    }
    case "tier.decision": {
      const advice = d.advice as Record<string, unknown> | undefined;
      next = {
        ...next,
        active_tier: (d.selected as Tier) ?? next.active_tier,
        thinking: (d.selected_effort as SessionView["thinking"]) ?? next.thinking,
      };
      if (d.reason !== "explicit_selection" && d.reason !== "anti_slump_priority")
        next = {
          ...next,
          baseline_tier: (d.selected as Tier) ?? next.baseline_tier,
          ...(advice?.mode === "tier" ? { explicit_model: null } : {}),
        };
      break;
    }
    case "effort.changed": {
      next = {
        ...next,
        active_tier: (d.active_tier as Tier) ?? next.active_tier,
        model: typeof d.active_model === "string" ? d.active_model : next.model,
      };
      break;
    }
    case "context.usage": {
      const usage = d as unknown as ContextUsage;
      if (
        (!next.contextUsageSeq || compareDecimal(evt.seq, next.contextUsageSeq) > 0) &&
        canApplyContextUsage(next.contextUsage, usage)
      ) {
        next = { ...next, contextUsage: usage, contextUsageSeq: evt.seq };
      }
      break;
    }
    case "input.enqueued": {
      // 标题只来自服务端会话字段；用户消息事件不再本地推导标题。
      // Titles come only from the server session field; input events never derive titles locally.
      const id = String(d.message_id ?? d.input_id ?? "");
      next = {
        ...next,
        messages: upsertMessage(next.messages, {
          message_id: id,
          session_id: next.session_id,
          role: d.role === "system_notification" ? "system_notification" : "user",
          notification: jobNotification(d),
          text: String(d.text ?? ""),
          finalized: true,
          seq: evt.seq,
          gseq: evt.gseq,
          at_ms: evt.at_ms,
          contentDeferred: d.content_deferred === true,
          attachments: Array.isArray(d.attachments) ? d.attachments : undefined,
          attachmentDelivery: typeof d.attachment_delivery === "string" ? d.attachment_delivery : undefined,
        }),
      };
      break;
    }
    case "run.started": {
      next = {
        ...next,
        activeRunId: evt.run_id ?? (d.run_id as string) ?? next.activeRunId,
      };
      break;
    }
    case "run.finished": {
      const finishedRunId = evt.run_id ?? (d.run_id as string);
      next = {
        ...next,
        activeRunId: next.activeRunId === finishedRunId ? null : next.activeRunId,
        liveBlocks: {},
        messages: markRunResult(
          next.messages.filter((m) => m.finalized),
          finishedRunId,
          String(d.status),
          typeof d.reason === "string" ? d.reason : undefined,
        ),
        active_tier:
          typeof d.reverted_to_baseline_tier === "string" ? (d.reverted_to_baseline_tier as Tier) : next.active_tier,
      };
      break;
    }
    case "message.started": {
      const messageId = String(d.message_id ?? "");
      const role = String(d.role ?? "assistant");
      const alreadyFinalized = next.messages.some((m) => m.message_id === messageId && m.finalized);
      if (messageId && !alreadyFinalized && !next.liveBlocks[messageId]) {
        next = {
          ...next,
          liveBlocks: {
            ...next.liveBlocks,
            [messageId]: {
              session_id: next.session_id,
              message_id: messageId,
              rev: "0",
              text: "",
              role,
            },
          },
        };
      }
      break;
    }
    case "message.finalized": {
      const messageId = String(d.message_id ?? "");
      const role = String(d.role ?? "assistant");
      if (role === "harness_note") break;
      // A user finalization commits the answer's context, not a new send time.
      const position = (role === "user" ? next.events.find((e) => humanInputId(e) === messageId) : undefined) ?? evt;
      const live = next.liveBlocks[messageId];
      const text =
        typeof d.text === "string"
          ? d.text
          : (live?.text ?? (typeof d.content_ref === "string" ? `[ref:${d.content_ref}]` : ""));
      const restLive = { ...next.liveBlocks };
      delete restLive[messageId];
      const terminal = evt.run_id
        ? next.events.find((e) => e.type === "run.finished" && (e.run_id ?? e.data.run_id) === evt.run_id)
        : undefined;
      next = {
        ...next,
        liveBlocks: restLive,
        messages: upsertMessage(next.messages, {
          message_id: messageId,
          run_id: evt.run_id ?? undefined,
          status: d.finish === "cancelled" ? "cancelled" : "",
          failureReason: undefined,
          session_id: next.session_id,
          role: role === "system_notification" ? role : (live?.role ?? role),
          notification: jobNotification(d),
          text,
          reasoning: typeof d.reasoning === "string" ? d.reasoning : undefined,
          thinkingStatus: d.thinking_status as import("./types.ts").ThinkingStatus | undefined,
          parts: Array.isArray(d.parts) ? d.parts : undefined,
          orderSource: d.order_source as TimelineMessage["orderSource"],
          attachments: Array.isArray(d.attachments) ? d.attachments : undefined,
          rawThinkingTokens: typeof d.raw_thinking_tokens === "number" ? d.raw_thinking_tokens : undefined,
          backend: typeof d.backend === "string" ? d.backend : undefined,
          actualModel: typeof d.actual_model === "string" ? d.actual_model : undefined,
          selectedModel: typeof d.selected_model === "string" ? d.selected_model : undefined,
          contentDeferred: d.content_deferred === true,
          reasoningDeferred: d.reasoning_deferred === true,
          finalized: true,
          gseq: position.gseq,
          seq: position.seq,
          at_ms: position.at_ms,
          extracted_notes: Array.isArray(d.extracted_notes) ? (d.extracted_notes as string[]) : undefined,
        }),
      };
      if (terminal)
        next = {
          ...next,
          messages: markRunResult(
            next.messages,
            evt.run_id,
            String(terminal.data.status),
            typeof terminal.data.reason === "string" ? terminal.data.reason : undefined,
          ),
        };
      break;
    }
    case "permission.requested": {
      const permId = String(d.permission_id ?? "");
      if (permId && !next.pendingPermissions.some((p) => p.permission_id === permId)) {
        next = {
          ...next,
          pendingPermissions: [
            ...next.pendingPermissions,
            {
              permission_id: permId,
              call_id: String(d.call_id ?? ""),
              action: String(d.action ?? "tool"),
              resources: Array.isArray(d.resources) ? (d.resources as string[]) : [],
              preview: typeof d.preview === "string" ? d.preview : undefined,
              suggested_rule:
                d.suggested_rule && typeof d.suggested_rule === "object" && !Array.isArray(d.suggested_rule)
                  ? (d.suggested_rule as PermissionRule)
                  : undefined,
              expires_at_ms: Number(d.expires_at_ms ?? 0),
            },
          ],
        };
      }
      break;
    }
    case "permission.resolved": {
      const permId = String(d.permission_id ?? "");
      next = {
        ...next,
        pendingPermissions: next.pendingPermissions.filter((p) => p.permission_id !== permId),
      };
      break;
    }
    case "context.bridge_handoff_mode": {
      next = {
        ...next,
        claudeInTurnHandoff: {
          enabled: d.enabled === true,
          transport: String(d.transport ?? ""),
          message: typeof d.message === "string" ? d.message : undefined,
        },
      };
      break;
    }
    case "note.recorded": {
      const noteId = String(d.note_id ?? "");
      if (noteId) {
        const note = {
          note_id: noteId,
          session_id: next.session_id,
          kind: String(d.kind ?? "note"),
          task_key: typeof d.task_key === "string" ? d.task_key : undefined,
          status: typeof d.status === "string" ? d.status : undefined,
          content: String(d.content ?? ""),
          evidence_seq:
            typeof d.evidence_seq === "string" || Number.isSafeInteger(d.evidence_seq)
              ? String(d.evidence_seq)
              : undefined,
          evidence_status: typeof d.evidence_status === "string" ? d.evidence_status : undefined,
          is_pinned: Boolean(d.is_pinned),
          source: String(d.source ?? "inline_note"),
        };
        const exists = next.ledgerNotes.some((n) => n.note_id === noteId);
        next = {
          ...next,
          ledgerNotes: exists
            ? next.ledgerNotes.map((n) => (n.note_id === noteId ? note : n))
            : [...next.ledgerNotes, note],
        };
      }
      break;
    }
    case "pin.changed": {
      const targetKind = (d.target_kind as "message" | "file_slice" | "note") ?? "note";
      const targetId = String(d.target_id ?? "");
      const pinned = Boolean(d.pinned);
      const filtered = next.pinnedItems.filter((p) => !(p.target_kind === targetKind && p.target_id === targetId));
      next = {
        ...next,
        pinnedItems: pinned ? [...filtered, { target_kind: targetKind, target_id: targetId, pinned: true }] : filtered,
        ledgerNotes:
          targetKind === "note"
            ? next.ledgerNotes.map((n) => (n.note_id === targetId ? { ...n, is_pinned: pinned } : n))
            : next.ledgerNotes,
      };
      break;
    }
    // 同一不可变激活投影用于在线和重连 / The same immutable activation projection drives live and replay.
    case "context.activated": {
      if (
        ["skeletal_handoff", "rewind_squash", "revert"].includes(String(d.reason)) &&
        (!next.contextUsageSeq || compareDecimal(evt.seq, next.contextUsageSeq) > 0)
      ) {
        next = { ...next, contextUsage: undefined, contextUsageSeq: evt.seq };
      }
      if (d.reason === "skeletal_handoff") {
        // 换窗只换模型上下文：界面保留全部历史与进行中的流式块，另记下已折叠的消息供之后回退使用 /
        // A window switch changes only the model context; keep history and live blocks, remembering folded ids for later reverts.
        if (Array.isArray(d.active_message_ids)) {
          const active = new Set(d.active_message_ids as string[]);
          next = {
            ...next,
            foldedMessageIds: [
              ...new Set([
                ...(next.foldedMessageIds ?? []),
                ...next.messages.filter((m) => !active.has(m.message_id)).map((m) => m.message_id),
              ]),
            ],
          };
        }
        break;
      }
      if (Array.isArray(d.active_message_ids)) {
        // 历史定稿事件是保留索引；回退可重新激活已折叠消息 / Retained finalizations index messages that a revert may reactivate.
        const index = new Map(next.messages.map((message) => [message.message_id, message]));
        const userInputs = new Map<string, DurableEvent>();
        const finalizedIds = new Set<string>();
        for (const event of next.events) {
          if (!carriesMessageText(event)) continue;
          const data = event.data;
          const id = String(data.message_id ?? (event.type === "input.enqueued" ? data.input_id : undefined) ?? "");
          const inputId = humanInputId(event);
          if (inputId && !userInputs.has(inputId)) userInputs.set(inputId, event);
          if (event.type === "message.finalized") finalizedIds.add(id);
          const position = userInputs.get(id) ?? event;
          index.set(id, {
            ...index.get(id),
            message_id: id,
            session_id: next.session_id,
            run_id: event.run_id ?? index.get(id)?.run_id,
            role: String(data.role ?? (event.type === "input.enqueued" ? "user" : "assistant")),
            notification: jobNotification(data) ?? index.get(id)?.notification,
            attachments: Array.isArray(data.attachments) ? data.attachments : index.get(id)?.attachments,
            attachmentDelivery:
              typeof data.attachment_delivery === "string"
                ? data.attachment_delivery
                : index.get(id)?.attachmentDelivery,
            thinkingStatus: data.thinking_status as TimelineMessage["thinkingStatus"],
            parts: Array.isArray(data.parts) ? data.parts : undefined,
            orderSource: data.order_source as TimelineMessage["orderSource"],
            text: String(data.text ?? ""),
            contentDeferred: data.content_deferred === true,
            reasoning: typeof data.reasoning === "string" ? data.reasoning : index.get(id)?.reasoning,
            reasoningDeferred: data.reasoning_deferred === true,
            finalized: true,
            seq: position.seq,
            gseq: position.gseq,
            at_ms: position.at_ms,
            extracted_notes: Array.isArray(data.extracted_notes) ? (data.extracted_notes as string[]) : undefined,
          });
        }
        const active = (d.active_message_ids as string[]).flatMap((id) => {
          const message = index.get(id);
          return message ? [message] : [];
        });
        // 早于回退点的已折叠消息仍属于可见历史 / Folded messages older than the revert point remain visible history.
        const activeIds = new Set(active.map((m) => m.message_id));
        const cut = typeof d.through_seq === "string" ? d.through_seq : "0";
        const folded = (next.foldedMessageIds ?? [])
          .flatMap((id) => {
            const message = index.get(id);
            return message?.seq && !activeIds.has(id) && compareDecimal(message.seq, cut) <= 0 ? [message] : [];
          })
          .sort((a, b) => compareDecimal(a.seq!, b.seq!));
        // Squash removes messages from model context, not human sends from the transcript.
        // Other activations still keep unfinalized inputs only before the revert cut.
        const messages = [...folded, ...active];
        const kept = new Set(messages.map((m) => m.message_id));
        // 通知开的回合，工具卡和回复都挂在通知这条消息下面：压缩后丢掉通知，整个回合就从历史里消失。
        // 没有产出的通知（比如刚开始就被打断）照旧不留。
        // A run started by a notification hangs its tool cards and reply under the notification message, so dropping
        // the notification at a squash removes the whole run from the transcript. One with no output is still dropped.
        let notificationsWithOutput: Set<string> | undefined;
        for (const m of next.messages) {
          if (kept.has(m.message_id)) continue;
          const isNotification = m.role === "system_notification" || !!m.notification;
          if (isNotification) {
            if (d.reason !== "rewind_squash") continue;
            notificationsWithOutput ??= notificationTurnsWithOutput(next.events);
            if (!notificationsWithOutput.has(m.message_id)) continue;
          } else if (m.role !== "user") continue;
          const preserveSquashedInput =
            isNotification || (d.reason === "rewind_squash" && userInputs.has(m.message_id));
          const message = index.get(m.message_id);
          if (
            !message?.seq ||
            (!preserveSquashedInput && (finalizedIds.has(m.message_id) || compareDecimal(message.seq, cut) > 0))
          )
            continue;
          const at = messages.findIndex((other) => !!other.seq && compareDecimal(other.seq, message.seq!) > 0);
          messages.splice(at < 0 ? messages.length : at, 0, message);
        }
        next = { ...next, messages, liveBlocks: {} };
      }
      break;
    }
    case "checkpoint.sealed": {
      const cpId = String(d.checkpoint_id ?? "");
      if (cpId && !next.checkpoints.includes(cpId)) {
        next = {
          ...next,
          checkpoints: [...next.checkpoints, cpId],
        };
      }
      break;
    }
  }

  return next;
}

export function reduceState(state: AppState, action: StateAction): AppState {
  switch (action.type) {
    case "connection.status": {
      return {
        ...state,
        connection: {
          ...state.connection,
          status: action.status,
          lastError: action.error !== undefined ? action.error : state.connection.lastError,
        },
      };
    }

    case "connection.initialized": {
      return {
        ...state,
        connection: {
          ...state.connection,
          status: "connected",
          serverInstanceId: action.serverInstanceId,
          logEpoch: action.logEpoch,
          device: action.device,
          advertisedMethods: action.advertisedMethods,
          // 重连后服务端可能已换版本，之前的“不支持”标记作废 / The server may have changed, so drop earlier marks.
          unsupportedMethods: {},
          lastError: null,
        },
      };
    }

    case "baseline.commit": {
      const { baseline } = action;
      const nextSessions = { ...state.sessions };
      // A baseline owns its requested streams, not other cached sessions.
      const replaced = new Set(baseline.sessionIds ?? []);
      for (const evt of baseline.timeline) if (evt.stream_id && evt.stream_id !== "global") replaced.add(evt.stream_id);
      for (const block of baseline.liveBlocks) replaced.add(block.session_id);
      const loaded = new Map<string, Map<string, LoadedFinalizedContent>>();
      const loadedTools = new Map<string, DurableEvent>();
      for (const sid of replaced) {
        const previous = state.sessions[sid];
        for (const event of previous?.events ?? []) {
          if (event.type === "tool.state" && event.data.replay_content_deferred === false)
            loadedTools.set(event.event_id, event);
        }
        loaded.set(sid, loadedFinalizedText(previous));
        nextSessions[sid] = freshReplaySession(sid, previous);
      }

      if (baseline.historyBeforeSeq && baseline.sessionIds?.length === 1) {
        nextSessions[baseline.sessionIds[0]].historyBeforeSeq = baseline.historyBeforeSeq;
      }

      // Group timeline events by stream_id
      const sortedTimeline = [...baseline.timeline].sort((a, b) => compareDecimal(a.gseq, b.gseq));
      const deletedIds = new Set<string>();
      for (const evt of sortedTimeline) {
        if (evt.type === "session.deleted" && typeof evt.data?.session_id === "string") {
          deletedIds.add(evt.data.session_id);
          delete nextSessions[evt.data.session_id];
        }
      }
      const nextQuotaBuckets = { ...state.quotaBuckets };
      let nextCacheTtlRemainingMs = state.cacheTtlRemainingMs;
      let nextCacheTtlObservedAtMs = state.cacheTtlObservedAtMs;

      for (const evt of sortedTimeline) {
        if (evt.type === "quota.updated") {
          const qb = evt.data as unknown as QuotaBucketStatus;
          if (qb.quota_bucket_id) {
            nextQuotaBuckets[qb.quota_bucket_id] = qb;
          }
        }
        if (evt.type === "usage.recorded" && typeof evt.data?.cache_ttl_remaining_ms === "number") {
          nextCacheTtlRemainingMs = evt.data.cache_ttl_remaining_ms;
          nextCacheTtlObservedAtMs = evt.at_ms ?? Date.now();
        }
        const sid = evt.stream_id || "global";
        if (sid === "global" || deletedIds.has(sid)) continue;
        const cur = nextSessions[sid] ?? createEmptySession(sid);
        const cachedTool =
          evt.type === "tool.state" && evt.data.replay_content_deferred === true
            ? loadedTools.get(evt.event_id)
            : undefined;
        nextSessions[sid] = applyEventToSession(cur, cachedTool ?? hydrateReplayEvent(evt, loaded.get(sid)));
      }

      for (const block of baseline.liveBlocks) {
        const cur = nextSessions[block.session_id] ?? createEmptySession(block.session_id);
        if (cur.messages.some((m) => m.message_id === block.message_id && m.finalized)) {
          continue;
        }
        nextSessions[block.session_id] = {
          ...cur,
          liveBlocks: {
            ...cur.liveBlocks,
            [block.message_id]: block,
          },
        };
      }

      const sortedActive = sortSessions(Object.values(nextSessions).filter((s) => !s.archived));
      const sortedAll = sortSessions(Object.values(nextSessions));
      const keepExisting = state.activeSessionId && nextSessions[state.activeSessionId] ? state.activeSessionId : null;
      const activeSessionId =
        action.keepHome && !state.activeSessionId
          ? null
          : (keepExisting ?? sortedActive[0]?.session_id ?? sortedAll[0]?.session_id ?? null);

      return {
        ...state,
        sessions: nextSessions,
        activeSessionId,
        quotaBuckets: nextQuotaBuckets,
        cacheTtlRemainingMs: nextCacheTtlRemainingMs,
        cacheTtlObservedAtMs: nextCacheTtlObservedAtMs,
      };
    }

    case "tool.content.loaded": {
      const current = state.sessions[action.sessionId];
      if (!current) return state;
      const events = current.events.map((event) =>
        event.type === "tool.state" && event.seq === action.seq && event.data.replay_content_deferred === true
          ? { ...event, data: { ...event.data, ...action.fields, replay_content_deferred: false } }
          : event,
      );
      return { ...state, sessions: { ...state.sessions, [action.sessionId]: { ...current, events } } };
    }

    case "message.content.loaded": {
      const session = state.sessions[action.sessionId];
      if (!session) return state;
      const isReasoning = action.field === "reasoning";
      const updated = {
        ...session,
        messages: session.messages.map((m) =>
          m.message_id === action.messageId
            ? isReasoning
              ? { ...m, reasoning: action.text, reasoningDeferred: false }
              : { ...m, text: action.text, contentDeferred: false }
            : m,
        ),
        events: session.events.map((event) => {
          if (isReasoning) {
            return event.type === "message.finalized" && event.data.message_id === action.messageId
              ? { ...event, data: { ...event.data, reasoning: action.text, reasoning_deferred: false } }
              : event;
          }
          return carriesMessageText(event) && (event.data.message_id ?? event.data.input_id) === action.messageId
            ? { ...event, data: { ...event.data, text: action.text, content_deferred: false } }
            : event;
        }),
      };
      return { ...state, sessions: { ...state.sessions, [action.sessionId]: updated } };
    }
    case "event.received": {
      const evt = action.event;
      let nextState = state;

      // Global quota update
      if (evt.type === "quota.updated") {
        const qb = evt.data as unknown as QuotaBucketStatus;
        if (qb.quota_bucket_id) {
          nextState = {
            ...nextState,
            quotaBuckets: {
              ...nextState.quotaBuckets,
              [qb.quota_bucket_id]: qb,
            },
          };
        }
      }

      if (evt.type === "usage.recorded" && typeof evt.data?.cache_ttl_remaining_ms === "number") {
        nextState = {
          ...nextState,
          cacheTtlRemainingMs: evt.data.cache_ttl_remaining_ms,
          cacheTtlObservedAtMs: evt.at_ms ?? Date.now(),
        };
      }

      const sid = evt.stream_id || "global";
      if (sid === "global") {
        if (evt.type === "session.deleted" && typeof evt.data?.session_id === "string") {
          const delId = evt.data.session_id;
          const remaining = { ...nextState.sessions };
          delete remaining[delId];
          const nextActive =
            nextState.activeSessionId === delId
              ? (sortSessions(Object.values(remaining).filter((s) => !s.archived))[0]?.session_id ??
                sortSessions(Object.values(remaining))[0]?.session_id ??
                null)
              : nextState.activeSessionId;
          return { ...nextState, sessions: remaining, activeSessionId: nextActive };
        }
        return nextState;
      }

      const existing = nextState.sessions[sid] ?? createEmptySession(sid);
      const updatedSession = applyEventToSession(existing, evt);

      return {
        ...nextState,
        sessions: {
          ...nextState.sessions,
          [sid]: updatedSession,
        },
        activeSessionId: nextState.activeSessionId ?? (action.keepHome ? null : sid),
      };
    }

    case "stream.delta": {
      const d = action.delta;
      const session = state.sessions[d.session_id] ?? createEmptySession(d.session_id);
      if (session.messages.some((m) => m.message_id === d.message_id && m.finalized)) {
        return state;
      }
      const prev = session.liveBlocks[d.message_id];
      if (prev && compareDecimal(d.rev, prev.rev) < 0) {
        return state;
      }
      const nextText = typeof d.text === "string" ? d.text : (prev?.text ?? "") + (d.delta ?? "");
      const nextReasoning = d.reasoning ?? prev?.reasoning;
      const nextThinkingTokens =
        d.thinking_tokens !== undefined
          ? d.thinking_tokens > 0
            ? d.thinking_tokens
            : undefined
          : prev?.thinking_tokens;
      const nextUpdatedAtMs =
        d.updated_at_ms !== undefined ? (d.updated_at_ms > 0 ? d.updated_at_ms : undefined) : prev?.updated_at_ms;
      const changed =
        !prev ||
        compareDecimal(d.rev, prev.rev) > 0 ||
        prev.text !== nextText ||
        (d.reasoning !== undefined && d.reasoning !== prev.reasoning) ||
        nextThinkingTokens !== prev.thinking_tokens;
      const hasContent = nextText.length > 0 || (nextReasoning ?? "").length > 0 || (nextThinkingTokens ?? 0) > 0;
      const updated: SessionLiveBlock = {
        session_id: d.session_id,
        message_id: d.message_id,
        rev: d.rev,
        text: nextText,
        reasoning: nextReasoning,
        role: d.role ?? prev?.role ?? "assistant",
        thinking_tokens: nextThinkingTokens,
        updated_at_ms: nextUpdatedAtMs,
        lastEventSeq: changed && hasContent ? session.lastSeq : prev?.lastEventSeq,
      };
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [d.session_id]: {
            ...session,
            liveBlocks: {
              ...session.liveBlocks,
              [d.message_id]: updated,
            },
          },
        },
      };
    }

    case "stream.snapshot": {
      const b = action.block;
      const session = state.sessions[b.session_id] ?? createEmptySession(b.session_id);
      if (session.messages.some((m) => m.message_id === b.message_id && m.finalized)) {
        return state;
      }
      const prev = session.liveBlocks[b.message_id];
      if (prev && compareDecimal(b.rev, prev.rev) < 0) {
        return state;
      }
      const nextReasoning = b.reasoning ?? prev?.reasoning;
      const nextThinkingTokens = b.thinking_tokens && b.thinking_tokens > 0 ? b.thinking_tokens : undefined;
      const nextUpdatedAtMs = b.updated_at_ms && b.updated_at_ms > 0 ? b.updated_at_ms : undefined;
      const changed =
        !prev ||
        compareDecimal(b.rev, prev.rev) > 0 ||
        b.text !== prev.text ||
        (b.reasoning !== undefined && b.reasoning !== prev.reasoning) ||
        nextThinkingTokens !== prev.thinking_tokens;
      const hasContent = b.text.length > 0 || (nextReasoning ?? "").length > 0 || (nextThinkingTokens ?? 0) > 0;
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [b.session_id]: {
            ...session,
            liveBlocks: {
              ...session.liveBlocks,
              [b.message_id]: {
                ...prev,
                ...b,
                thinking_tokens: nextThinkingTokens,
                updated_at_ms: nextUpdatedAtMs,
                role: b.role ?? prev?.role ?? "assistant",
                lastEventSeq: changed && hasContent ? session.lastSeq : prev?.lastEventSeq,
              },
            },
          },
        },
      };
    }

    case "session.history_prepended": {
      const current = state.sessions[action.sessionId];
      if (!current || current.archived || current.historyBeforeSeq !== action.before) return state;
      const loaded = loadedFinalizedText(current);
      const events = new Map(action.events.map((event) => [event.event_id, event]));
      for (const event of current.events) events.set(event.event_id, event);
      // Rebuild historical derivations in order without rewinding the live/CAS state.
      const history = [...events.values()]
        .sort((a, b) => compareDecimal(a.gseq, b.gseq))
        .reduce(
          (session, event) => applyEventToSession(session, hydrateReplayEvent(event, loaded)),
          freshReplaySession(action.sessionId, current),
        );
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: {
            ...current,
            historyBeforeSeq: action.earlier,
            events: history.events,
            seenGseqs: history.seenGseqs,
            seenEventIds: history.seenEventIds,
            messages: history.messages,
            foldedMessageIds: history.foldedMessageIds,
          },
        },
      };
    }

    case "session.history_loaded": {
      const current = state.sessions[action.sessionId];
      if (!current?.archived) return state;
      // Pages have all arrived: replace the timeline and its dedupe indexes together.
      const loaded = loadedFinalizedText(current);
      const history = action.events.reduce(
        (session, event) => applyEventToSession(session, hydrateReplayEvent(event, loaded)),
        freshReplaySession(action.sessionId, current),
      );
      // This is an archive view, not a live stream; older events cannot change its directory status.
      return {
        ...state,
        sessions: {
          ...state.sessions,
          [action.sessionId]: {
            ...history,
            archived: true,
            activeRunId: null,
            title: current.title,
            liveBlocks: {},
            // 目录可能已同步到更新的修订号，旧快照不得让它倒退 / A newer directory revision must survive an older snapshot.
            lastSeq: compareDecimal(current.lastSeq, history.lastSeq) > 0 ? current.lastSeq : history.lastSeq,
            lastEventGseq:
              compareDecimal(current.lastEventGseq ?? "0", history.lastEventGseq ?? "0") > 0
                ? current.lastEventGseq
                : history.lastEventGseq,
            pendingPermissions: [],
            baseline_tier: current.baseline_tier,
            active_tier: current.active_tier,
          },
        },
      };
    }

    case "session.select": {
      return {
        ...state,
        activeSessionId: action.sessionId,
        sessions: {
          ...state.sessions,
          [action.sessionId]: state.sessions[action.sessionId] ?? createEmptySession(action.sessionId, action.title),
        },
      };
    }

    case "session.directory_synced": {
      const nextSessions: Record<string, SessionView> = { ...state.sessions };
      for (const item of action.items) {
        const sid = item.session_id;
        if (!sid || sid === "global") continue;
        const prev = nextSessions[sid] ?? createEmptySession(sid);
        const lastActivityAtMs = Math.max(
          prev.lastActivityAtMs ?? 0,
          item.last_active_at_ms ?? item.updated_at_ms ?? 0,
        );
        const lastUserAtMs = Math.max(prev.lastUserAtMs ?? 0, item.last_user_at_ms ?? 0);
        const lastEventGseq =
          item.last_event_gseq && compareDecimal(item.last_event_gseq, prev.lastEventGseq ?? "0") > 0
            ? item.last_event_gseq
            : prev.lastEventGseq;
        const lastSeq = item.seq && compareDecimal(item.seq, prev.lastSeq) > 0 ? item.seq : prev.lastSeq;
        // 目录响应可能比会话事件晚到；较旧的目录快照不能把标题改回占位符。
        // Do not let an older directory reply overwrite newer timeline state.
        const stale = compareDecimal(item.last_event_gseq ?? "0", prev.lastEventGseq ?? "0") < 0;
        nextSessions[sid] = {
          ...prev,
          activeRunId: !stale && item.active_run_id !== undefined ? item.active_run_id : prev.activeRunId,
          origin: item.origin ?? prev.origin,
          workspaceId: item.workspace_id ?? prev.workspaceId,
          workspacePath: item.workspace_path ?? prev.workspacePath,
          title: stale ? prev.title : (item.title ?? prev.title),
          baseline_tier: stale ? prev.baseline_tier : (item.baseline_tier ?? prev.baseline_tier),
          active_tier: stale ? prev.active_tier : (item.active_tier ?? prev.active_tier),
          archived: stale
            ? prev.archived
            : typeof item.archived === "boolean"
              ? item.archived
              : item.state === "archived"
                ? true
                : prev.archived,
          lastActivityAtMs: lastActivityAtMs > 0 ? lastActivityAtMs : prev.lastActivityAtMs,
          lastUserAtMs: lastUserAtMs > 0 ? lastUserAtMs : prev.lastUserAtMs,
          lastEventGseq,
          lastSeq,
        };
        if (!stale) nextSessions[sid] = applyUltra(nextSessions[sid], item.ultra, item.seq);
      }
      const activePool = sortSessions(Object.values(nextSessions).filter((s) => !s.archived));
      const keepActive =
        state.activeSessionId &&
        nextSessions[state.activeSessionId] &&
        (!nextSessions[state.activeSessionId].archived || state.activeSessionId === action.openedArchive)
          ? state.activeSessionId
          : null;
      const activeSessionId =
        action.keepHome && !state.activeSessionId
          ? null
          : (keepActive ?? activePool[0]?.session_id ?? state.activeSessionId ?? null);
      const nextWorkspaces = Array.isArray(action.workspaces) ? action.workspaces : state.workspaces;
      return {
        ...state,
        sessions: nextSessions,
        workspaces: nextWorkspaces,
        activeSessionId,
      };
    }

    case "session.deleted": {
      if (!state.sessions[action.sessionId]) return state;
      const remaining = { ...state.sessions };
      delete remaining[action.sessionId];
      const activePool = sortSessions(Object.values(remaining).filter((s) => !s.archived));
      const nextActive =
        state.activeSessionId === action.sessionId
          ? (activePool[0]?.session_id ?? sortSessions(Object.values(remaining))[0]?.session_id ?? null)
          : state.activeSessionId;
      return {
        ...state,
        sessions: remaining,
        activeSessionId: nextActive,
      };
    }

    case "capability.unsupported": {
      const notice =
        action.message ?? `${action.method}: CAPABILITY_UNSUPPORTED (服务端暂不支持 / Unavailable on server)`;
      return {
        ...state,
        connection: {
          ...state.connection,
          unsupportedMethods: {
            ...state.connection.unsupportedMethods,
            [action.method]: true,
          },
        },
        notices: action.method === "usage.get" ? state.notices : pushNotice(state.notices, notice),
      };
    }

    case "features.updated": {
      const normalized = normalizeFeatures(action.features);
      return {
        ...state,
        features: normalized,
        activePreset: action.activePreset !== undefined ? action.activePreset : detectPreset(normalized),
      };
    }

    case "tiers.updated": {
      return {
        ...state,
        tiers: action.tiers,
        availableModels: action.availableModels ?? state.availableModels,
      };
    }

    case "usage.updated": {
      const nextBuckets = { ...state.quotaBuckets };
      if (action.quotaBuckets) {
        for (const qb of action.quotaBuckets) {
          nextBuckets[qb.quota_bucket_id] = qb;
        }
      }
      return {
        ...state,
        quotaBuckets: nextBuckets,
        cacheTtlRemainingMs:
          action.cacheTtlRemainingMs !== undefined ? action.cacheTtlRemainingMs : state.cacheTtlRemainingMs,
        cacheTtlObservedAtMs: action.observedAtMs ?? Date.now(),
      };
    }

    case "permission.expired": {
      return {
        ...state,
        sessions: Object.fromEntries(
          Object.entries(state.sessions).map(([id, s]) => [
            id,
            { ...s, pendingPermissions: s.pendingPermissions.filter((p) => p.permission_id !== action.permissionId) },
          ]),
        ),
        notices: pushNotice(state.notices, "这个审批已失效"),
      };
    }
    case "notice.push": {
      // 同一条提示只留一份：断线重连期间每次失败的调用都会再推一次，会刷出一整屏相同的提示。
      // One copy per message: while reconnecting every failed call pushes it again and floods the page.
      const notices = pushNotice(state.notices, action.message);
      return notices === state.notices ? state : { ...state, notices };
    }

    case "notice.clear": {
      return {
        ...state,
        notices: state.notices.filter((_, i) => i !== action.index),
      };
    }

    default:
      return state;
  }
}
