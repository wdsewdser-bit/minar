import { compareSeq, laterSeq } from "../lib/seq.ts";
import type {
  ContextUsage,
  DurableEvent,
  HarnessFeatures,
  JobNotification,
  PermissionRule,
  SessionView,
  ThinkingStatus,
  Tier,
  TimelineMessage,
} from "../types.ts";
import { carriesMessageText } from "./loadedText.ts";
import { blockerSummary, canApplyContextUsage, safetyBlockReason } from "./selectors.ts";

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
  const hasReply = messages.some(
    (m) => m.run_id === runId && m.role === "assistant" && (!!m.text.trim() || m.contentDeferred),
  );
  // A failed turn may already have committed tool results even without a visible answer.
  // Do not present the original input as a retryable failed draft in that case.
  const hasToolResult = messages.some((m) => m.run_id === runId && m.role === "tool" && m.finalized);
  if (status === "failed" && (blockerSummary(reason) || safetyBlockReason(reason))) {
    return messages.map((m) => (m.run_id === runId ? { ...m, status: undefined, failureReason: undefined } : m));
  }
  const failed = status === "failed" || status === "uncertain";
  let lastMessage: TimelineMessage | undefined;
  let lastAssistant: TimelineMessage | undefined;
  let lastUser: TimelineMessage | undefined;
  if (failed) {
    for (const m of messages) {
      if (m.run_id !== runId || m.role === "system_notification" || !m.finalized) continue;
      if (!lastMessage || compareSeq(m.seq, lastMessage.seq) >= 0) lastMessage = m;
      if (m.role === "assistant" && (!lastAssistant || compareSeq(m.seq, lastAssistant.seq) >= 0)) lastAssistant = m;
      if (m.role === "user" && (!lastUser || compareSeq(m.seq, lastUser.seq) >= 0)) lastUser = m;
    }
  }
  const failureMessage =
    hasReply || hasToolResult ? (lastAssistant ?? lastMessage) : (lastUser ?? lastAssistant ?? lastMessage);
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

function upsertMessage(messages: TimelineMessage[], msg: TimelineMessage): TimelineMessage[] {
  const idx = messages.findIndex((m) => m.message_id === msg.message_id);
  if (idx === -1) return [...messages, msg];
  const next = [...messages];
  next[idx] = { ...next[idx], ...msg };
  if (msg.role === "system_notification") next[idx].notification ??= messages[idx].notification;
  return next;
}

export function applyUltra(session: SessionView, value: unknown, seq?: string): SessionView {
  if (typeof value !== "boolean" || compareSeq(seq, session.ultraSeq) < 0) return session;
  return { ...session, ultra: value, ultraSeq: seq };
}

function humanInputId(event: DurableEvent): string | undefined {
  if (event.type !== "input.enqueued" || event.data.role === "system_notification") return undefined;
  return String(event.data.message_id ?? event.data.input_id ?? "") || undefined;
}

/** Notifications whose turn had something to show: text, thinking or a tool call. */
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
      // Tool events carry no run id; they count for the open run.
      const owner = byRun.get(event.run_id ?? openRun ?? "");
      if (owner) out.add(owner);
    }
  }
  return out;
}

type EventData = NonNullable<DurableEvent["data"]>;

/** The store merges a new value into the object it holds. An object that belongs to an event of the log must not be that one. */
const ownCopy = <T extends object | undefined>(value: T): T => (value ? { ...value } : value);

function sessionCreated(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  const quota = (d.features as Partial<HarnessFeatures> | undefined)?.enable_turn_quota;
  if (typeof quota === "boolean") next.turnQuotaEnabled = quota;
  next = {
    ...next,
    workspaceId: typeof d.workspace_id === "string" && d.workspace_id ? d.workspace_id : next.workspaceId,
    workspacePath: typeof d.workspace_path === "string" && d.workspace_path ? d.workspace_path : next.workspacePath,
    title: typeof d.title === "string" && d.title ? d.title : next.title,
    origin: typeof d.origin === "string" ? d.origin : next.origin,
    autoTierSelection: ownCopy(d.auto_tier_selection as SessionView["autoTierSelection"]),
    baselineTier: (d.baseline_tier as Tier) ?? next.baselineTier,
    activeTier: (d.active_tier as Tier) ?? next.activeTier,
    model: typeof d.model === "string" ? d.model : next.model,
    explicitModel: typeof d.explicit_model === "string" ? d.explicit_model : null,
    thinking: d.thinking as SessionView["thinking"],
    policyId: typeof d.policy_id === "string" ? d.policy_id : "default",
  };
  next = applyUltra(next, d.ultra, evt.seq);
  return next;
}

function sessionChanged(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  const patch = (d.patch as Record<string, unknown>) ?? {};
  const quota = (patch.features as Partial<HarnessFeatures> | undefined)?.enable_turn_quota;
  if (typeof quota === "boolean") next.turnQuotaEnabled = quota;
  next = {
    ...next,
    title: typeof patch.title === "string" ? patch.title : next.title,
    archived: typeof patch.archived === "boolean" ? patch.archived : next.archived,
    explicitModel: patch.explicit_model !== undefined ? (patch.explicit_model as string | null) : next.explicitModel,
    thinking: patch.thinking !== undefined ? (patch.thinking as SessionView["thinking"]) : next.thinking,
    policyId: typeof patch.policy_id === "string" ? patch.policy_id : next.policyId,
    autoTierSelection: ownCopy(patch.auto_tier_selection as SessionView["autoTierSelection"]) ?? next.autoTierSelection,
    baselineTier: (patch.baseline_tier as Tier) ?? next.baselineTier,
    activeTier: (patch.active_tier as Tier) ?? (patch.baseline_tier as Tier) ?? next.activeTier,
  };
  if (typeof next.explicitModel === "string" && typeof next.thinking === "string")
    next = { ...next, thinkingByModel: { ...next.thinkingByModel, [next.explicitModel]: next.thinking } };
  next = applyUltra(next, patch.ultra, evt.seq);
  return next;
}

function tierDecided(next: SessionView, d: EventData): SessionView {
  const advice = d.advice as Record<string, unknown> | undefined;
  next = {
    ...next,
    activeTier: (d.selected as Tier) ?? next.activeTier,
    thinking: (d.selected_effort as SessionView["thinking"]) ?? next.thinking,
  };
  if (d.reason !== "explicit_selection" && d.reason !== "anti_slump_priority")
    next = {
      ...next,
      baselineTier: (d.selected as Tier) ?? next.baselineTier,
      ...(advice?.mode === "tier" ? { explicitModel: null } : {}),
    };
  return next;
}

function effortChanged(next: SessionView, d: EventData): SessionView {
  next = {
    ...next,
    activeTier: (d.active_tier as Tier) ?? next.activeTier,
    model: typeof d.active_model === "string" ? d.active_model : next.model,
  };
  return next;
}

function contextUsed(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  const usage = d as unknown as ContextUsage;
  if (
    (!next.contextUsageSeq || compareSeq(evt.seq, next.contextUsageSeq) > 0) &&
    canApplyContextUsage(next.contextUsage, usage)
  ) {
    next = { ...next, contextUsage: ownCopy(usage), contextUsageSeq: evt.seq };
  }
  return next;
}

function inputEnqueued(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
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
  return next;
}

function runStarted(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  next = {
    ...next,
    activeRunId: evt.run_id ?? (d.run_id as string) ?? next.activeRunId,
  };
  return next;
}

function runFinished(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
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
    activeTier:
      typeof d.reverted_to_baseline_tier === "string" ? (d.reverted_to_baseline_tier as Tier) : next.activeTier,
  };
  return next;
}

function messageFinalized(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  const messageId = String(d.message_id ?? "");
  const role = String(d.role ?? "assistant");
  if (role === "harness_note") return next;
  // A user finalization commits the answer's context, not a new send time.
  const position = (role === "user" ? next.events.find((e) => humanInputId(e) === messageId) : undefined) ?? evt;
  const live = next.liveBlocks[messageId];
  const rawText =
    typeof d.text === "string"
      ? d.text
      : (live?.text ?? (typeof d.content_ref === "string" ? `[ref:${d.content_ref}]` : ""));
  // The runtime emits a reserved placeholder when no assistant text survived.
  // It is a durable failure marker, not a reply. Only recognize incomplete
  // assistant finalizations, never a successful model quoting the same words.
  const failurePlaceholder =
    role === "assistant" &&
    d.complete === false &&
    d.content_deferred !== true &&
    d.origin !== "model" &&
    (d.source as { kind?: string } | undefined)?.kind !== "model" &&
    (d.finish === "partial" || d.finish === "cancelled" || d.finish === "error") &&
    (rawText === "(The last turn failed and is not finished.)" ||
      rawText === "(The last turn was cancelled and is not finished.)");
  const text = failurePlaceholder ? "" : rawText;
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
      thinkingStatus: d.thinking_status as ThinkingStatus | undefined,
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
  return next;
}

function permissionRequested(next: SessionView, d: EventData): SessionView {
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
  return next;
}

function permissionResolved(next: SessionView, d: EventData): SessionView {
  const permId = String(d.permission_id ?? "");
  next = {
    ...next,
    pendingPermissions: next.pendingPermissions.filter((p) => p.permission_id !== permId),
  };
  return next;
}

function handoffModeSet(next: SessionView, d: EventData): SessionView {
  next = {
    ...next,
    claudeInTurnHandoff: {
      enabled: d.enabled === true,
      transport: String(d.transport ?? ""),
      message: typeof d.message === "string" ? d.message : undefined,
    },
  };
  return next;
}

function noteRecorded(next: SessionView, d: EventData): SessionView {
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
        typeof d.evidence_seq === "string" || Number.isSafeInteger(d.evidence_seq) ? String(d.evidence_seq) : undefined,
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
  return next;
}

function pinChanged(next: SessionView, d: EventData): SessionView {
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
  return next;
}

// The same immutable activation projection drives live and replay.
function contextActivated(next: SessionView, evt: DurableEvent, d: EventData): SessionView {
  if (
    ["skeletal_handoff", "rewind_squash", "revert"].includes(String(d.reason)) &&
    (!next.contextUsageSeq || compareSeq(evt.seq, next.contextUsageSeq) > 0)
  ) {
    next = { ...next, contextUsage: undefined, contextUsageSeq: evt.seq };
  }
  if (d.reason === "skeletal_handoff") {
    // A window switch changes only the model context; keep history and live blocks, remembering folded ids for
    // later reverts.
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
    return next;
  }
  if (Array.isArray(d.active_message_ids)) {
    // Retained finalizations index messages that a revert may reactivate.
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
          typeof data.attachment_delivery === "string" ? data.attachment_delivery : index.get(id)?.attachmentDelivery,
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
    // Folded messages older than the revert point remain visible history.
    const activeIds = new Set(active.map((m) => m.message_id));
    const cut = typeof d.through_seq === "string" ? d.through_seq : "0";
    const folded = (next.foldedMessageIds ?? [])
      .flatMap((id) => {
        const message = index.get(id);
        return message?.seq && !activeIds.has(id) && compareSeq(message.seq, cut) <= 0 ? [message] : [];
      })
      .sort((a, b) => compareSeq(a.seq!, b.seq!));
    // Squash removes messages from model context, not human sends from the transcript.
    // Other activations still keep unfinalized inputs only before the revert cut.
    const messages = [...folded, ...active];
    const kept = new Set(messages.map((m) => m.message_id));
    // A run started by a notification hangs its tool cards and reply under the notification message, so dropping
    // the notification at a squash removes the whole run from the transcript. One with no output is still
    // dropped.
    let notificationsWithOutput: Set<string> | undefined;
    for (const m of next.messages) {
      if (kept.has(m.message_id)) continue;
      const isNotification = m.role === "system_notification" || !!m.notification;
      if (isNotification) {
        if (d.reason !== "rewind_squash") continue;
        notificationsWithOutput ??= notificationTurnsWithOutput(next.events);
        if (!notificationsWithOutput.has(m.message_id)) continue;
      } else if (m.role !== "user") continue;
      const preserveSquashedInput = isNotification || (d.reason === "rewind_squash" && userInputs.has(m.message_id));
      const message = index.get(m.message_id);
      if (
        !message?.seq ||
        (!preserveSquashedInput && (finalizedIds.has(m.message_id) || compareSeq(message.seq, cut) > 0))
      )
        continue;
      const at = messages.findIndex((other) => !!other.seq && compareSeq(other.seq, message.seq!) > 0);
      messages.splice(at < 0 ? messages.length : at, 0, message);
    }
    next = { ...next, messages, liveBlocks: {} };
  }
  return next;
}

function checkpointSealed(next: SessionView, d: EventData): SessionView {
  const cpId = String(d.checkpoint_id ?? "");
  if (cpId && !next.checkpoints.includes(cpId)) {
    next = {
      ...next,
      checkpoints: [...next.checkpoints, cpId],
    };
  }
  return next;
}

export function projectEvent(session: SessionView, events: DurableEvent[], evt: DurableEvent): SessionView {
  const next: SessionView = {
    ...session,
    events,
    lastActivityAtMs: Math.max(session.lastActivityAtMs ?? 0, evt.at_ms),
    lastUserAtMs:
      evt.type === "input.enqueued" && (evt.data?.role ?? "user") === "user"
        ? Math.max(session.lastUserAtMs ?? 0, evt.at_ms)
        : session.lastUserAtMs,
    lastEventGseq: compareSeq(evt.gseq, session.lastEventGseq) > 0 ? evt.gseq : session.lastEventGseq,
    lastSeq: laterSeq(evt.seq, session.lastSeq),
  };

  const d = evt.data ?? {};

  switch (evt.type) {
    case "session.created":
      return sessionCreated(next, evt, d);
    case "session.changed":
      return sessionChanged(next, evt, d);
    case "tier.decision":
      return tierDecided(next, d);
    case "effort.changed":
      return effortChanged(next, d);
    case "context.usage":
      return contextUsed(next, evt, d);
    case "input.enqueued":
      return inputEnqueued(next, evt, d);
    case "run.started":
      return runStarted(next, evt, d);
    case "run.finished":
      return runFinished(next, evt, d);
    case "message.finalized":
      return messageFinalized(next, evt, d);
    case "permission.requested":
      return permissionRequested(next, d);
    case "permission.resolved":
      return permissionResolved(next, d);
    case "context.bridge_handoff_mode":
      return handoffModeSet(next, d);
    case "note.recorded":
      return noteRecorded(next, d);
    case "pin.changed":
      return pinChanged(next, d);
    // The same immutable activation projection drives live and replay.
    case "context.activated":
      return contextActivated(next, evt, d);
    case "checkpoint.sealed":
      return checkpointSealed(next, d);
  }

  return next;
}
