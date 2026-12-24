import type { DurableEvent } from "../types.ts";

function isCanonicalUnsignedDecimal(s: string): boolean {
  const len = s.length;
  if (len === 0) return false;
  if (len === 1) return s.charCodeAt(0) >= 48 && s.charCodeAt(0) <= 57;
  if (s.charCodeAt(0) < 49 || s.charCodeAt(0) > 57) return false;
  for (let i = 1; i < len; i++) {
    const c = s.charCodeAt(i);
    if (c < 48 || c > 57) return false;
  }
  return true;
}

export function compareDecimal(a: string, b: string): number {
  const sa = a || "0";
  const sb = b || "0";
  if (sa === sb) return 0;
  if (isCanonicalUnsignedDecimal(sa) && isCanonicalUnsignedDecimal(sb)) {
    if (sa.length !== sb.length) return sa.length < sb.length ? -1 : 1;
    return sa < sb ? -1 : 1;
  }
  const ba = BigInt(sa);
  const bb = BigInt(sb);
  if (ba < bb) return -1;
  if (ba > bb) return 1;
  return 0;
}

// Event arrays and their entries are published immutably. Matching endpoints
// alone is insufficient when deferred content replaces an interior event.
export function hasEventPrefix(events: readonly DurableEvent[], prefix: readonly DurableEvent[], len: number): boolean {
  if (events.length < len) return false;
  if (events === prefix) return true;
  for (let i = 0; i < len; i++) if (events[i] !== prefix[i]) return false;
  return true;
}

export function createTurnAuxScanner(isPre: (type: string) => boolean) {
  let turnScanEvents: readonly DurableEvent[] = [];
  let turnScanLen = 0;
  let turnPre: DurableEvent[] = [];
  let turnHasParts = false;
  let turnCallData = new Map<string, DurableEvent[]>();
  let turnFirstRestAt: number | undefined;
  return (list: readonly DurableEvent[]) => {
    const isAppend = turnScanLen > 0 && hasEventPrefix(list, turnScanEvents, turnScanLen);
    const start = isAppend ? turnScanLen : 0;
    if (!isAppend) {
      turnPre = [];
      turnHasParts = false;
      turnCallData = new Map();
      turnFirstRestAt = undefined;
    }
    let preChanged = !isAppend;
    for (let i = start; i < list.length; i++) {
      const e = list[i];
      if (isPre(e.type)) {
        if (!preChanged) {
          turnPre = [...turnPre];
          preChanged = true;
        }
        turnPre.push(e);
      } else if (turnFirstRestAt === undefined && e.at_ms) {
        turnFirstRestAt = e.at_ms;
      }
      if (!turnHasParts && e.type === "message.part") turnHasParts = true;
      const cid = e.data?.call_id;
      if (typeof cid === "string" && (e.type === "tool.state" || e.type.startsWith("subagent."))) {
        const prev = turnCallData.get(cid);
        turnCallData.set(cid, prev ? [...prev, e] : [e]);
      }
    }
    turnScanEvents = list;
    turnScanLen = list.length;
    return { pre: turnPre, parts: turnHasParts, callData: turnCallData, firstAt: turnFirstRestAt };
  };
}

export function orderedTurnParts(events: DurableEvent[]): Array<{
  seq: string;
  kind: "text" | "reasoning" | "tool";
  message_id?: string;
  call_id?: string;
  text?: string;
  data: Record<string, unknown>;
}> {
  const tools = new Map<string, DurableEvent>();
  const result: Array<{
    seq: string;
    kind: "text" | "reasoning" | "tool";
    message_id?: string;
    call_id?: string;
    text?: string;
    data: Record<string, unknown>;
  }> = [];
  for (const e of [...events].sort((a, b) => compareDecimal(a.seq, b.seq))) {
    if (e.type === "message.part") {
      result.push({
        seq: e.seq,
        kind: e.data.kind as "text" | "reasoning",
        message_id: String(e.data.message_id),
        text: String(e.data.text ?? ""),
        data: e.data,
      });
    }
    if (e.type === "tool.state") {
      const id = String(e.data.call_id);
      const first = tools.get(id);
      tools.set(id, e);
      if (!first) result.push({ seq: e.seq, kind: "tool", call_id: id, data: e.data });
      else {
        const part = result.find((p) => p.call_id === id);
        if (part) part.data = e.data;
      }
    }
  }
  return result;
}

export interface AppendCacheEntry<S> {
  events: readonly DurableEvent[];
  len: number;
  first: DurableEvent | undefined;
  last: DurableEvent | undefined;
  state: S;
}

export function runAppendCache<S>(
  cache: AppendCacheEntry<S>[],
  events: readonly DurableEvent[],
  maxEntries: number,
  init: () => S,
  step: (state: S, event: DurableEvent, index: number) => void,
): S {
  const n = events.length;
  if (n === 0) return init();
  const first = events[0];
  const last = events[n - 1];
  for (let i = 0; i < cache.length; i++) {
    const entry = cache[i];
    if (entry.events === events && entry.len === n) {
      if (i > 0) {
        cache.splice(i, 1);
        cache.unshift(entry);
      }
      return entry.state;
    }
  }
  let bestIdx = -1;
  let bestLen = 0;
  for (let i = 0; i < cache.length; i++) {
    const entry = cache[i];
    if (
      entry.len > bestLen &&
      entry.len < n &&
      entry.first === first &&
      events[entry.len - 1] === entry.last &&
      hasEventPrefix(events, entry.events, entry.len)
    ) {
      bestIdx = i;
      bestLen = entry.len;
    }
  }
  if (bestIdx >= 0) {
    const entry = cache[bestIdx];
    for (let i = entry.len; i < n; i++) step(entry.state, events[i], i);
    entry.events = events;
    entry.len = n;
    entry.last = last;
    if (bestIdx > 0) {
      cache.splice(bestIdx, 1);
      cache.unshift(entry);
    }
    return entry.state;
  }
  const state = init();
  for (let i = 0; i < n; i++) step(state, events[i], i);
  cache.unshift({ events, len: n, first, last, state });
  if (cache.length > maxEntries) cache.length = maxEntries;
  return state;
}

export interface WeakAppendCache<S> {
  byArray: WeakMap<readonly DurableEvent[], AppendCacheEntry<S>>;
  recent: Array<WeakRef<readonly DurableEvent[]>>;
}

export function createWeakAppendCache<S>(): WeakAppendCache<S> {
  return { byArray: new WeakMap(), recent: [] };
}

/**
 * WeakMap-backed incremental append cache: deleted/replaced session event arrays
 * are automatically reclaimed by GC instead of pinning large arrays globally.
 */
export function runWeakAppendCache<S>(
  cache: WeakAppendCache<S>,
  events: readonly DurableEvent[],
  maxRecent: number,
  init: () => S,
  step: (state: S, event: DurableEvent, index: number) => void,
): S {
  const n = events.length;
  if (n === 0) return init();
  const first = events[0];
  const last = events[n - 1];
  const direct = cache.byArray.get(events);
  if (direct) {
    if (direct.len === n && direct.first === first && direct.last === last) {
      return direct.state;
    }
    if (direct.len < n && direct.first === first && events[direct.len - 1] === direct.last) {
      for (let i = direct.len; i < n; i++) step(direct.state, events[i], i);
      direct.len = n;
      direct.last = last;
      return direct.state;
    }
  }
  let bestEntry: AppendCacheEntry<S> | undefined;
  let bestLen = 0;
  for (let i = cache.recent.length - 1; i >= 0; i--) {
    const arr = cache.recent[i].deref();
    if (!arr) {
      cache.recent.splice(i, 1);
      continue;
    }
    const entry = cache.byArray.get(arr);
    if (!entry) continue;
    if (
      entry.len > bestLen &&
      entry.len < n &&
      entry.first === first &&
      events[entry.len - 1] === entry.last &&
      hasEventPrefix(events, arr, entry.len)
    ) {
      bestEntry = entry;
      bestLen = entry.len;
    }
  }
  if (bestEntry) {
    for (let i = bestEntry.len; i < n; i++) step(bestEntry.state, events[i], i);
    const updated: AppendCacheEntry<S> = { events, len: n, first, last, state: bestEntry.state };
    cache.byArray.set(events, updated);
    cache.recent.unshift(new WeakRef(events));
    if (cache.recent.length > maxRecent) cache.recent.length = maxRecent;
    return bestEntry.state;
  }
  const state = init();
  for (let i = 0; i < n; i++) step(state, events[i], i);
  const entry: AppendCacheEntry<S> = { events, len: n, first, last, state };
  cache.byArray.set(events, entry);
  cache.recent.unshift(new WeakRef(events));
  if (cache.recent.length > maxRecent) cache.recent.length = maxRecent;
  return state;
}
