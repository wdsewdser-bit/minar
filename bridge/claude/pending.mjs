// Pending requests, tool gate and turn tracker.
import crypto from "node:crypto";

import { userContent } from "./user-content.mjs";

export class AsyncInputQueue {
  constructor(initialPrompt = null, sessionId = "") {
    this.initialPrompt = initialPrompt;
    this.#queue = [];
    this.#waiters = [];
    this.#ended = false;
    if (initialPrompt !== null && initialPrompt !== undefined) {
      this.pushUserText(initialPrompt, sessionId);
    }
  }

  #queue;
  #waiters;
  #ended;

  pushUserText(text, sessionId = "") {
    if (this.#ended) {
      throw new Error("Cannot push to ended AsyncInputQueue");
    }
    const msg = {
      type: "user",
      message: { role: "user", content: userContent(text) },
      parent_tool_use_id: null,
      session_id: sessionId || "",
    };
    if (this.#waiters.length > 0) {
      const resolve = this.#waiters.shift();
      resolve({ value: msg, done: false });
    } else {
      this.#queue.push(msg);
    }
  }

  end() {
    if (this.#ended) return;
    this.#ended = true;
    while (this.#waiters.length > 0) {
      const resolve = this.#waiters.shift();
      resolve({ value: undefined, done: true });
    }
  }

  get ended() {
    return this.#ended;
  }

  [Symbol.asyncIterator]() {
    return {
      next: () => {
        if (this.#queue.length > 0) {
          return Promise.resolve({ value: this.#queue.shift(), done: false });
        }
        if (this.#ended) {
          return Promise.resolve({ value: undefined, done: true });
        }
        return new Promise((resolve) => {
          this.#waiters.push(resolve);
        });
      },
      return: () => {
        this.end();
        return Promise.resolve({ value: undefined, done: true });
      },
    };
  }
}

export class PendingRequestTracker {
  constructor() {
    this.#pending = new Map();
  }

  #pending;

  add(id = crypto.randomUUID(), meta = {}) {
    if (this.#pending.has(id)) {
      throw new Error(`Duplicate pending request id: ${id}`);
    }
    let resolveFn;
    let rejectFn;
    const promise = new Promise((resolve, reject) => {
      resolveFn = resolve;
      rejectFn = reject;
    });
    this.#pending.set(id, { id, meta, createdAt: Date.now(), resolve: resolveFn, reject: rejectFn });
    return { id, promise };
  }

  resolve(id, value) {
    const entry = this.#pending.get(id);
    if (!entry) return false;
    this.#pending.delete(id);
    entry.resolve(value);
    return true;
  }

  reject(id, err) {
    const entry = this.#pending.get(id);
    if (!entry) return false;
    this.#pending.delete(id);
    entry.reject(err);
    return true;
  }

  rejectAll(err) {
    for (const [id, entry] of this.#pending.entries()) {
      this.#pending.delete(id);
      entry.reject(err);
    }
  }

  has(id) {
    return this.#pending.has(id);
  }

  get size() {
    return this.#pending.size;
  }

  list() {
    return [...this.#pending.values()].map(({ id, meta, createdAt }) => ({ id, meta, createdAt }));
  }
}

export class ToolGateTracker {
  constructor() {
    this.#openTools = new Map();
  }

  #openTools;

  onToolUse(toolUseId, name = "unknown") {
    if (!toolUseId) return;
    this.#openTools.set(toolUseId, { id: toolUseId, name, openedAt: Date.now() });
  }

  onToolResult(toolUseId) {
    if (!toolUseId) return false;
    return this.#openTools.delete(toolUseId);
  }

  hasOpenTools() {
    return this.#openTools.size > 0;
  }

  listOpen() {
    return [...this.#openTools.values()];
  }

  clear() {
    this.#openTools.clear();
  }
}

/**
 * Tracks per-turn metadata, true last_assistant_uuid, tool-closed safe_rewind_anchor, and deduped usage.
 */
export class TurnTracker {
  constructor({ turnId, transport, resumeUsed = false, resumeSessionAt = null }) {
    this.turnId = turnId;
    this.transport = transport;
    this.resumeUsed = resumeUsed;
    this.resumeSessionAt = resumeSessionAt;
    this.startedAt = Date.now();
    this.usageByMessageId = new Map();
    this.assistantUuids = [];
    this.lastAssistantUuid = null;
    this.safeRewindAnchor = null;
    this.resultEvent = null;
    this.sawToolUse = false;
    this.sawAnyOutput = false;
    this.interrupted = false;
    this.messages = []; // that reached the turn while it ran
    this.ending = false; // its model reads no message any more
    this.#openToolIds = new Set();
  }

  #messagesRead = 0;
  #openToolIds;
  #cacheRequests = new Map();

  beginNativeWindow() {
    this.assistantUuids = [];
    this.lastAssistantUuid = null;
    this.safeRewindAnchor = null;
    this.#openToolIds.clear();
  }

  /** The model gets a message only with the results of the next batch of tool calls. */
  get unreadMessages() {
    return this.messages.slice(this.#messagesRead);
  }

  get messageWaits() {
    return this.unreadMessages.length > 0;
  }

  messagesAreRead() {
    this.#messagesRead = this.messages.length;
  }

  recordCacheRequest(message) {
    const model = message?.model;
    if (!message?.id || model === "<synthetic>") return;
    const firstSeen = this.#cacheRequests.get(message.id);
    // message_start fixes request order, even when final assistant snapshots arrive later.
    this.#cacheRequests.set(message.id, {
      model: firstSeen?.model ?? model,
      cache_read: message.usage?.cache_read_input_tokens ?? firstSeen?.cache_read,
      cache_write: message.usage?.cache_creation_input_tokens ?? firstSeen?.cache_write,
    });
  }

  cacheRequestBounds() {
    const requests = [...this.#cacheRequests.values()];
    return { first: requests[0], last: requests.at(-1) };
  }

  recordAssistantMessage(ev) {
    if (!ev?.message) return;
    this.sawAnyOutput = true;
    const content = Array.isArray(ev.message.content) ? ev.message.content : [];
    const kinds = content.map((c) => c.type);

    for (const c of content) {
      if (c?.type === "tool_use" && c.id) {
        this.#openToolIds.add(c.id);
        this.sawToolUse = true;
      }
    }

    // Rewind anchors must be tool-closed AND survive thinking-tail stripping.
    // Keep tool_closed as tool metadata; rewind_safe excludes pure thinking entries.
    const toolClosed = this.#openToolIds.size === 0;
    const rewindSafe =
      toolClosed &&
      kinds.some((kind) => typeof kind === "string" && kind !== "thinking" && kind !== "redacted_thinking");
    if (ev.uuid) {
      this.lastAssistantUuid = ev.uuid;
      this.assistantUuids.push({ uuid: ev.uuid, kinds, tool_closed: toolClosed, rewind_safe: rewindSafe });
      if (rewindSafe) {
        this.safeRewindAnchor = ev.uuid;
      }
    }

    if (ev.message.id && ev.message.usage) {
      this.usageByMessageId.set(ev.message.id, ev.message.usage);
    }
  }

  recordUserMessage(ev) {
    const content = ev?.message?.content;
    if (!Array.isArray(content)) return;
    for (const c of content) {
      if (c?.type === "tool_result" && c.tool_use_id) {
        this.#openToolIds.delete(c.tool_use_id);
      }
    }
  }

  summarizeUsage() {
    const perRequest = [...this.usageByMessageId.values()].map((u) => ({
      input: u.input_tokens ?? 0,
      cache_read: u.cache_read_input_tokens ?? 0,
      cache_write: u.cache_creation_input_tokens ?? 0,
      output: u.output_tokens ?? 0,
    }));
    const lastReq = perRequest.at(-1) || null;
    const ru = this.resultEvent?.usage;
    const resultUsage = ru
      ? {
          input: ru.input_tokens ?? 0,
          cache_read: ru.cache_read_input_tokens ?? 0,
          cache_write: ru.cache_creation_input_tokens ?? 0,
          output: ru.output_tokens ?? 0,
          thinking: ru.output_tokens_details?.thinking_tokens ?? 0,
        }
      : null;
    return { perRequest, lastRequest: lastReq, resultUsage };
  }
}

/** The background tasks inside the SDK that still run, by native conversation. */
export class BackgroundTasks {
  #running = new Map();

  get size() {
    return this.#running.size;
  }

  observe(msg) {
    if (msg?.type !== "system" || !msg.session_id) return;
    // Native windows can differ within a Harness run. A snapshot only replaces
    // the set belonging to the native conversation that emitted it.
    let tasks = this.#running.get(msg.session_id) ?? new Set();
    if (msg.subtype === "background_tasks_changed") {
      if (!Array.isArray(msg.tasks)) return;
      tasks = new Set(msg.tasks.map((task) => task?.task_id).filter(Boolean));
    } else if (
      (msg.subtype === "task_started" && msg.is_backgrounded !== false) ||
      (msg.subtype === "task_updated" && msg.patch?.is_backgrounded === true)
    ) {
      tasks.add(msg.task_id);
    } else if (msg.subtype === "task_notification") {
      tasks.delete(msg.task_id);
    } else {
      return;
    }
    if (tasks.size) this.#running.set(msg.session_id, tasks);
    else this.#running.delete(msg.session_id);
  }
}
