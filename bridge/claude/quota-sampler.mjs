// Asks Claude for the usage of the account. The endpoint shares its rate limit with the Claude app: ask seldom, and less
// often while it fails.

import { AsyncInputQueue } from "./pending.mjs";
import { mergeWindows, quotaSampleOrder, usageWindows } from "./quota.mjs";

export const UNKNOWN_QUOTA = Object.freeze({ windows: [], observed_at_ms: null, stale: true });
const ANSWER_MS = 1500;
const MAX_SAMPLES = 32;

const askUsage = (query) => query.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET?.({ skipBehaviors: true });

/** What the promise gives; an error if that takes too long. */
async function inTime(promise) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("quota timeout")), ANSWER_MS);
  });
  try {
    return await Promise.race([promise, late]);
  } finally {
    clearTimeout(timer);
  }
}

export class QuotaSampler {
  #emit;
  #minMs;
  #resultMinMs;
  #backoffMaxMs;
  #reading = { ...UNKNOWN_QUOTA };
  #changed = null;
  #order = 0n;
  #poll = null;
  #polledAt = 0;
  #failures = 0;
  #samples = new Map();
  #drains = new Map();

  constructor({ emit, minMs = 60_000, resultMinMs = 60_000, backoffMaxMs = 60 * 60_000 }) {
    this.#emit = emit;
    this.#minMs = minMs;
    this.#resultMinMs = resultMinMs;
    this.#backoffMaxMs = backoffMaxMs;
  }

  get polling() {
    return Boolean(this.#poll);
  }

  get draining() {
    return this.#drains.size > 0;
  }

  // Local callers can inspect all known windows. The host shares one account
  // across bridges: never stamp another window's cached value with this order.
  frame() {
    return this.#changed ? { ...this.#reading, windows: this.#changed } : this.#reading;
  }

  /** Takes the reading over, unless a later question is already answered. `partial`: the other windows stay known. */
  publish(reading, order, partial = false) {
    if (order <= this.#order) return false;
    this.#order = order;
    this.#changed = partial ? reading.windows : null;
    const windows = partial ? mergeWindows(this.#reading.windows, reading.windows) : reading.windows;
    this.#reading = { ...reading, windows, sample_order: order.toString() };
    this.#emit(this.frame());
    return true;
  }

  #pauseMs(afterResult) {
    const base = afterResult ? this.#resultMinMs : this.#minMs;
    if (!this.#failures) return base;
    return Math.max(base, Math.min(this.#backoffMaxMs, this.#minMs * 2 ** (this.#failures - 1)));
  }

  async poll(query, afterResult = false) {
    if (this.#poll) return this.#poll;
    if (typeof query?.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET !== "function") return this.#reading;
    if (this.#polledAt && Date.now() - this.#polledAt < this.#pauseMs(afterResult)) return this.#reading;
    this.#polledAt = Date.now();
    this.#poll = this.#pollNow(query);
    try {
      return await this.#poll;
    } finally {
      this.#poll = null;
    }
  }

  async #pollNow(query) {
    const order = quotaSampleOrder();
    let windows = [];
    try {
      windows = usageWindows(await inTime(askUsage(query)));
    } catch {
      /* a failed poll is not a new reading */
    }
    if (windows.length) {
      if (this.publish({ windows, observed_at_ms: Date.now(), stale: false }, order)) this.#failures = 0;
    } else if (order > this.#order) {
      this.#reading = { ...this.#reading, stale: true };
      this.#failures++;
      this.#emit(this.frame());
    }
    return this.#reading;
  }

  /** A reading of this moment. It must not wait for a poll, so it has a query of its own that gets no user input. */
  async fresh(openQuery) {
    const abortController = new AbortController();
    const input = new AsyncInputQueue();
    let query;
    const ask = async () => {
      query = await openQuery(input, abortController);
      if (!query) return UNKNOWN_QUOTA;
      const order = quotaSampleOrder();
      const data = await askUsage(query);
      const observed = Date.now();
      const windows = usageWindows(data, observed);
      return windows.length
        ? { windows, observed_at_ms: observed, stale: false, sample_order: order.toString() }
        : UNKNOWN_QUOTA;
    };
    try {
      return await inTime(ask());
    } catch {
      return UNKNOWN_QUOTA;
    } finally {
      input.end();
      abortController.abort();
      try {
        query?.close?.();
      } catch {
        /* isolated probe already closed */
      }
    }
  }

  /** The reading at the end of a run: a promise while it is being taken. */
  sampleOf(runId) {
    return this.#samples.get(runId) ?? UNKNOWN_QUOTA;
  }

  remember(runId, sample) {
    this.#samples.set(runId, sample);
    if (this.#samples.size > MAX_SAMPLES) this.#samples.delete(this.#samples.keys().next().value);
  }

  forget(runId) {
    this.#samples.delete(runId);
  }

  /** Reads the usage once more after the final result, while the next turn may already start. */
  sampleAtEnd(runId, boundary, { query, frames, input, abortController, onFrame }) {
    // Only the old control channel is kept. Its reader never publishes tail frames or touches the next turn.
    const closed = Promise.withResolvers();
    const drained = Promise.withResolvers();
    const close = () => {
      if (!this.#drains.delete(close)) return;
      clearTimeout(timer);
      closed.resolve();
      input.end();
      abortController.abort();
      try {
        query.close?.();
      } catch {
        /* SDK already exited */
      }
      drained.resolve();
    };
    const timer = setTimeout(close, ANSWER_MS);
    this.#drains.set(close, drained.promise);
    const sample = this.#sampleBefore(closed.promise, query, () => this.#drains.has(close)).finally(() => input.end());
    this.remember(
      runId,
      sample.then((reading) => ({ run_id: runId, boundary_at_ms: boundary, ...reading })),
    );
    void sample.then(async () => {
      const drain = async () => {
        while (this.#drains.has(close)) {
          const { value, done } = await frames.next();
          if (done || !this.#drains.has(close)) break;
          onFrame(value);
        }
      };
      try {
        if (this.#drains.has(close)) await Promise.race([drain(), closed.promise]);
      } catch {
        /* a detached reader cannot fail another turn */
      } finally {
        close();
      }
    });
  }

  async #sampleBefore(closed, query, isOpen) {
    const order = quotaSampleOrder();
    try {
      const data = await Promise.race([askUsage(query), closed]);
      const observed = Date.now();
      const windows = usageWindows(data, observed);
      if (windows.length && isOpen()) {
        const reading = { windows, observed_at_ms: observed, stale: false };
        // Keep the original run reading even if a later sample already won. The
        // host compares sample_order across bridges, independent of this local cache.
        const superseded = !this.publish(reading, order);
        if (!superseded) this.#failures = 0;
        return { ...reading, sample_order: order.toString(), ...(superseded && { superseded }) };
      }
    } catch {
      /* usage is best effort, never a turn error */
    }
    return UNKNOWN_QUOTA;
  }

  /** Waits for the queries that still read their tail. False if that takes longer. */
  async settle(timeoutMs = 2500) {
    const limit = Number.isFinite(Number(timeoutMs)) ? Number(timeoutMs) : 2500;
    const deadline = Date.now() + Math.max(0, Math.min(10_000, limit));
    while (this.draining) {
      const remaining = deadline - Date.now();
      if (remaining <= 0) return false;
      let timer;
      const late = new Promise((resolve) => {
        timer = setTimeout(() => resolve(true), remaining);
      });
      const timedOut = await Promise.race([Promise.allSettled(this.#drains.values()).then(() => false), late]);
      clearTimeout(timer);
      if (timedOut) return !this.draining;
    }
    return true;
  }

  stop() {
    for (const close of [...this.#drains.keys()]) close();
    this.#samples.clear();
  }
}
