// 待决请求、工具网关与回合跟踪器 / Pending requests, tool-gate, and turn tracker.
import crypto from 'node:crypto';

/**
 * 异步输入队列：向 Agent SDK query() 提供非阻塞流式用户输入（支持中途 steer）。
 * Async push queue providing non-blocking streaming user messages to Agent SDK query() (supports mid-turn steer).
 */
export class AsyncInputQueue {
  constructor(initialPrompt = null, sessionId = '') {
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

  pushUserText(text, sessionId = '') {
    if (this.#ended) {
      throw new Error('Cannot push to ended AsyncInputQueue');
    }
    const msg = {
      type: 'user',
      message: { role: 'user', content: String(text) },
      parent_tool_use_id: null,
      session_id: sessionId || '',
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

/**
 * 跟踪进行中的控制/RPC 请求 / Tracks in-flight control or RPC requests by request_id.
 */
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

/**
 * 跟踪当前回合内未闭合的 tool_use 调用（决定是否处于 Gated/工具循环中）。
 * Tracks open tool_use calls in the active turn (governs Gated/tool-loop safety checks).
 */
export class ToolGateTracker {
  constructor() {
    this.#openTools = new Map();
  }

  #openTools;

  onToolUse(toolUseId, name = 'unknown') {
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
 * 跟踪单回合元数据与按 message.id 去重的用量计量。
 * Tracks per-turn metadata and usage deduplicated by assistant message.id.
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
    this.anchorUuids = [];
    this.lastAssistantUuid = null;
    this.resultEvent = null;
    this.sawToolUse = false;
    this.sawAnyOutput = false;
    this.interrupted = false;
  }

  recordAssistantMessage(ev) {
    if (!ev?.message) return;
    this.sawAnyOutput = true;
    const content = Array.isArray(ev.message.content) ? ev.message.content : [];
    const kinds = content.map((c) => c.type);
    const hasNonThinking = kinds.some((k) => k !== 'thinking' && k !== 'redacted_thinking');
    if (ev.uuid) {
      this.assistantUuids.push({ uuid: ev.uuid, kinds, anchorable: hasNonThinking });
      if (hasNonThinking) {
        this.anchorUuids.push(ev.uuid);
        this.lastAssistantUuid = ev.uuid;
      } else if (!this.lastAssistantUuid) {
        this.lastAssistantUuid = ev.uuid;
      }
    }
    if (kinds.includes('tool_use')) {
      this.sawToolUse = true;
    }
    if (ev.message.id && ev.message.usage) {
      this.usageByMessageId.set(ev.message.id, ev.message.usage);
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
