// Every message of Claude passes here: it changes the state of the turn and then goes to the host.

import fs from "node:fs";
import { INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";
import { quotaSampleOrder, rateLimitWindow } from "./quota.mjs";
import { SessionState } from "./states.mjs";

/** The host ends a turn from which nothing comes for a time, so it hears at least this often that Claude is at work. */
const SIGN_OF_LIFE_MS = 10_000;

export class StreamEvents {
  #session;
  #quota;
  #sentAt = 0;

  constructor(session, { quota }) {
    this.#session = session;
    this.#quota = quota;
  }

  take(msg) {
    if (!msg || typeof msg !== "object") return;
    // The host stores what it gets as part of the conversation: the raw limits of the account must not be in there.
    if (msg.type === "rate_limit_event") return this.#onRateLimit(msg.rate_limit_info);
    const session = this.#session;
    const turn = session.activeTurn;
    if (msg.type === "result" && msg.is_error && turn?.quotaResetAtMs) {
      const reset = JSON.stringify({ reset_at_ms: turn.quotaResetAtMs });
      msg = { ...msg, result: "Claude usage limit rejected: " + reset };
    }
    trace(msg);
    if (msg.session_id) session.sessionId = msg.session_id;
    if (turn) followForHotGate(turn, msg);
    if (!msg.parent_tool_use_id) {
      if (msg.type === "stream_event" && msg.event?.type === "message_start")
        turn?.recordCacheRequest(msg.event.message);
      else if (msg.type === "assistant") turn?.recordCacheRequest(msg.message);
    }

    if (msg.type === "assistant" && msg.message) this.#onAssistant(msg);
    else if (msg.type === "user" && Array.isArray(msg.message?.content)) this.#onUser(msg);
    else if (msg.type === "control_response" && msg.response?.request_id) this.#onControlResponse(msg.response);
    else if (msg.type === "result") this.#onResult(msg);

    this.#send(msg);
  }

  #send(msg) {
    const now = Date.now();
    if (isUnread(msg) && now - this.#sentAt < SIGN_OF_LIFE_MS) return;
    this.#sentAt = now;
    this.#session.emit("stream_message", msg);
  }

  #onRateLimit(info) {
    if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1") return;
    const turn = this.#session.activeTurn;
    const windows = rateLimitWindow(info);
    if (turn && info?.status === "rejected" && !info.isUsingOverage) {
      const reset = windows.find((window) => window.id === info.rateLimitType)?.reset_at_ms;
      if (Number.isSafeInteger(reset) && reset > Date.now()) turn.quotaResetAtMs = reset;
    }
    if (windows.length)
      this.#quota.publish({ windows, observed_at_ms: Date.now(), stale: false }, quotaSampleOrder(), true);
  }

  #onAssistant(msg) {
    const session = this.#session;
    const turn = session.activeTurn;
    if (turn) {
      turn.recordAssistantMessage(msg);
      if (msg.message.model && msg.message.model !== "<synthetic>") turn.actualModel = msg.message.model;
      const seen = turn.assistantUuids.at(-1);
      if (session.sessionId && msg.uuid && seen?.uuid === msg.uuid) session.tailStrip.protect(seen);
    }
    const content = Array.isArray(msg.message.content) ? msg.message.content : [];
    for (const block of content) if (block?.type === "tool_use") session.pendingTools.onToolUse(block.id, block.name);
    if (session.pendingTools.hasOpenTools() && session.state === SessionState.REQUESTING)
      session.transition(SessionState.GATED, "tool_use_opened");
  }

  #onUser(msg) {
    const session = this.#session;
    session.activeTurn?.recordUserMessage(msg);
    for (const block of msg.message.content)
      if (block?.type === "tool_result" && block.tool_use_id) session.pendingTools.onToolResult(block.tool_use_id);
    if (!session.pendingTools.hasOpenTools() && session.state === SessionState.GATED)
      session.transition(SessionState.REQUESTING, "tool_results_closed");
  }

  #onControlResponse(response) {
    const session = this.#session;
    const id = response.request_id;
    if (response.subtype !== "error") {
      session.pendingRequests.resolve(id, response);
      return;
    }
    const message = response.error || "Control request rejected";
    session.emitWarning("INTERRUPT_CONTROL_REJECTED", `Control request ${id} failed: ${message}`, {
      request_id: id,
      response,
    });
    session.pendingRequests.reject(id, new BridgeError("CONTROL_REQUEST_REJECTED", message, { request_id: id }));
  }

  #onResult(msg) {
    const session = this.#session;
    if (session.activeTurn) session.activeTurn.resultEvent = msg;
    session.pendingTools.clear();
    if (session.state === SessionState.REQUESTING || session.state === SessionState.GATED)
      session.transition(SessionState.DRAINING, "result_received");
  }

  /** The summary of the turn for the host. The session has no active turn from here on. */
  endTurn() {
    const session = this.#session;
    const { tailStrip, activeTurn: turn } = session;
    const result = turn?.resultEvent;
    const interactive = session.channel === INTERACTIVE;
    const cacheCheck = tailStrip.checkTurn(turn);
    const cacheable = !interactive && session.cache.hasOptions && result && !result.is_error && !turn.interrupted;
    const summary = {
      turn_id: turn?.turnId || null,
      model: turn?.actualModel ?? turn?.requestedModel,
      at_ms: Date.now(),
      system_fingerprint: turn?.systemFingerprint,
      session_id: session.sessionId,
      is_error: Boolean(result?.is_error),
      ...(cacheable ? { cache_baseline_available: true } : {}),
      ...(result?.harness_batch_boundary_end ? { batch_boundary_end: true } : {}),
      ...(interactive && turn?.interrupted ? { interrupted: true } : {}),
      stop_reason: result?.stop_reason ?? null,
      result_text: result?.result ?? null,
      usage: turn ? turn.summarizeUsage() : { perRequest: [], lastRequest: null, resultUsage: null },
      cache_check: cacheCheck,
      ...(tailStrip.guard.strikes ? { tail_strip_guard: tailStrip.guard } : {}),
      assistant_uuids: turn?.assistantUuids || [],
      last_assistant_uuid: turn?.lastAssistantUuid || null,
      safe_rewind_anchor: turn?.safeRewindAnchor || null,
    };
    // Again for all of them: the conversation may have got its id only after the first entries.
    if (session.sessionId) for (const seen of summary.assistant_uuids) tailStrip.protect(seen);
    session.lastTurnSummary = summary;
    session.hot.end("turn_completed");
    session.activeTurn = null;
    if (cacheCheck) session.emit("tail_strip_cache_check", cacheCheck);
    session.emit("turn_completed", summary);
    return summary;
  }
}

/**
 * Of a message that is being written the host reads the text, the thinking and the counters (`on_stream_event` in
 * crates/providers). The rest it gets with the complete message: a large tool input alone comes in thousands of pieces.
 */
function isUnread(msg) {
  if (msg.type !== "stream_event") return false;
  const { type, delta } = msg.event ?? {};
  if (type === "content_block_delta") return typeof delta?.text !== "string" && typeof delta?.thinking !== "string";
  return type === "content_block_start" || type === "content_block_stop" || type === "ping";
}

/** A hot deployment may hold a turn only where Claude has nothing of its own running. */
function followForHotGate(turn, msg) {
  // A tool that runs for 30 s sends a tool_progress heartbeat whose parent is the tool itself, not a child of the SDK.
  // Real children show in their Agent/Task call and in their own messages.
  const startsChild =
    msg.type === "assistant" &&
    msg.message?.content?.some?.((b) => b?.type === "tool_use" && ["Agent", "Task"].includes(b.name));
  if ((msg.parent_tool_use_id && msg.type !== "tool_progress") || startsChild) turn.hotNested = true;
  if (!msg.parent_tool_use_id && msg.type === "stream_event") {
    if (msg.event?.type === "message_start") turn.hotMessageEnded = false;
    if (msg.event?.type === "message_stop") turn.hotMessageEnded = true;
  }
}

/** For live tests: the kinds and sizes of the messages, never their text. */
function trace(msg) {
  const file = process.env.HARNESS_CLAUDE_EVENT_TRACE;
  if (!file) return;
  const event = msg.event ?? {};
  const line = {
    at: Date.now(),
    type: msg.type,
    event: event.type,
    index: event.index,
    delta: event.delta?.type,
    textChars: event.delta?.text?.length ?? 0,
    thinkingChars: event.delta?.thinking?.length ?? 0,
    model: msg.message?.model ?? msg.model,
    modelUsage: msg.modelUsage ? Object.keys(msg.modelUsage) : undefined,
  };
  fs.appendFileSync(file, JSON.stringify(line) + "\n");
}
