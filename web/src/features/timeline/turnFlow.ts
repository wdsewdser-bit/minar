import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { DurableEvent, LiveBlock } from "../../types.ts";
import type { SessionTimelineProjection } from "./projection.ts";
import { handoffDetail, isWindowSwitch } from "./windowSwitch.ts";

/**
 * Whether the run a tool call belongs to is over. An interrupted run (a server restart, say) never delivers
 * the tool's final event, and once the session starts another run the old tool must stop showing as in
 * progress. Decided by run, not by the turn block on screen: a message arriving mid-run splits one run into
 * two blocks, and a tool in the first may still be running.
 */
export function callRunEnded(
  callRuns: ReadonlyMap<string, string>,
  callId: string,
  activeRunId?: string | null,
): boolean {
  if (!activeRunId) return true;
  const run = callRuns.get(callId);
  return run !== undefined && run !== activeRunId;
}

/**
 * Whether a tool call was handed to the background and its job is still running. A steer hands the running
 * tool off: its run is over, but the tool was not interrupted and reports back later.
 */
export function callInBackground(backgroundCalls: ReadonlyMap<string, string>, callId: string): boolean {
  const state = backgroundCalls.get(callId);
  return state === "running" || state === "queued";
}

export type GroupChildSegment =
  { kind: "reasoning"; key: string; text: string; messageId: string } | { kind: "tool"; key: string; callId: string };

export type FlowSegment =
  | GroupChildSegment
  | { kind: "text"; key: string; text: string; messageId: string }
  | { kind: "report"; key: string; callId: string; text: string; images?: unknown[] }
  /** What the main session told a subagent at work. */
  | { kind: "message"; key: string; callId: string }
  | { kind: "group"; key: string; callId: string; items: GroupChildSegment[] }
  | { kind: "window"; key: string; epochId?: string; detail: string };

/** The segment as its own type, or nothing when it is of another kind. */
export const ofKind = <K extends FlowSegment["kind"]>(segment: FlowSegment, kind: K) =>
  segment.kind === kind ? (segment as Extract<FlowSegment, { kind: K }>) : undefined;

/** A controlled quota wrap ends the model turn, not its background work. */
export const isQuotaWrapFinish = (e: DurableEvent) =>
  e.type === "run.finished" && e.data.reason === "quota_paused" && e.data.status === "cancelled";

/** Inline notes are ledger records; keep ones quoted in code. */
export const stripNotes = (text: string) =>
  !text.includes("<note")
    ? text.trimEnd()
    : text
        .replace(
          /(\x60{3}[\s\S]*?(?:\x60{3}|$)|\x60[^\x60\n]*\x60)|<note\b[^<>]*\/>|<note\b[^<>]*>[\s\S]*?<\/note>|<note\s+kind=(?![\s\S]*<\/note>)[\s\S]*$/g,
          (_m, code?: string) => code ?? "",
        )
        .trimEnd();

/**
 * Puts thinking, text parts and tool calls into one timeline by seq: neighbours of the same kind are joined,
 * and a call keeps the place where its call_id appeared first.
 */
function extractReportText(d: Record<string, unknown>): string {
  if (typeof d.text === "string" && d.text.trim()) return d.text.trim();
  for (const field of [d.arguments, d.input]) {
    if (field && typeof field === "object" && !Array.isArray(field)) {
      const t = (field as Record<string, unknown>).text;
      if (typeof t === "string" && t.trim()) return t.trim();
    }
  }
  return "";
}

type LiveTail = { messageId: string; text: string; reasoning: string; thinkingTokens?: number };

// Once a turn has durable parts the aggregate live card is hidden. Keep its
// not-yet-committed suffix visible without inserting provisional cursor rows.
export function pendingTurnTails(projection: SessionTimelineProjection, blocks: LiveBlock[]) {
  const tails = new Map<string, LiveTail>();
  for (const block of blocks) {
    const offset = projection.partOffsets.get(block.message_id);
    if (!offset?.anchor) continue;
    const separator = offset.text && offset.textStep !== offset.step && block.text[offset.text] === "\n" ? 1 : 0;
    const text = block.text.slice(offset.text + separator);
    const reasoning = block.reasoning?.slice(offset.reasoning) ?? "";
    const thinkingTokens = block.thinking_tokens;
    if (text || reasoning || thinkingTokens)
      tails.set(offset.anchor, { messageId: block.message_id, text, reasoning, thinkingTokens });
  }
  return tails;
}

export interface TurnFlowOptions {
  pending?: LiveTail;
  isPinnedOutside?: (seg: GroupChildSegment) => boolean;
  /** While running keep the trailing reasoning outside groups. */
  liveTail?: boolean;
}

export function resolveGroupFoldKey(callIds: readonly string[], liveGroupKeys: Map<string, string>): string {
  let key: string | undefined;
  for (const id of callIds) {
    const existing = liveGroupKeys.get(id);
    if (existing) {
      key = existing;
      break;
    }
  }
  if (!key && callIds.length > 0) {
    key = "group:" + callIds[0];
  }
  if (key) {
    for (const id of callIds) {
      liveGroupKeys.set(id, key);
    }
  }
  return key ?? "group:";
}

interface TurnFlowAcc {
  seen: Set<string>;
  reports: Map<string, number>; // callId -> index in rawOut
  handoffsByEpoch: Map<string, DurableEvent>;
  rawOut: FlowSegment[];
  // Cleaned segments mapped 1:1 from rawOut (null if empty stripped text)
  cleanedByRaw: (FlowSegment | null)[];
  cleanedOut: FlowSegment[];
  dirtyCleaned: boolean;
  // Stabilized grouped cache by mode key
  groupedCache: Map<string, FlowSegment[]>;
  // Incremental stripNotes cache for streaming tail text
  pendingStrip?: { raw: string; stripped: string };
}

function createTurnFlowAcc(): TurnFlowAcc {
  return {
    seen: new Set(),
    reports: new Map(),
    handoffsByEpoch: new Map(),
    rawOut: [],
    cleanedByRaw: [],
    cleanedOut: [],
    dirtyCleaned: false,
    groupedCache: new Map(),
  };
}

function stepTurnFlowAcc(st: TurnFlowAcc, e: DurableEvent): void {
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "context.bridge_handoff" && typeof d.epoch_id === "string") {
    st.handoffsByEpoch.set(d.epoch_id, e);
    // The reason can arrive after its card. Only the card of the same epoch takes it.
    const i = st.rawOut.findIndex((seg) => seg.kind === "window" && seg.epochId === d.epoch_id && !seg.detail);
    if (i >= 0) {
      const card: FlowSegment = {
        kind: "window",
        key: st.rawOut[i].key,
        epochId: d.epoch_id,
        detail: handoffDetail(e),
      };
      st.rawOut[i] = card;
      st.cleanedByRaw[i] = card;
      st.dirtyCleaned = true;
    }
    return;
  }
  if (isWindowSwitch(e)) {
    const epochId = typeof d.epoch_id === "string" ? d.epoch_id : undefined;
    const detail = epochId ? handoffDetail(st.handoffsByEpoch.get(epochId)) : "";
    const seg: FlowSegment = { kind: "window", key: e.seq, epochId, detail };
    st.rawOut.push(seg);
    st.cleanedByRaw.push(seg);
    st.dirtyCleaned = true;
    return;
  }
  if (e.type === "subagent.message") {
    // The main session shows it at the call that sent it. In the log of the subagent there is no such call.
    if (typeof d.call_id !== "string" || d.child_id !== e.stream_id || st.seen.has(d.call_id)) return;
    st.seen.add(d.call_id);
    const seg: FlowSegment = { kind: "message", key: e.seq, callId: d.call_id };
    st.rawOut.push(seg);
    st.cleanedByRaw.push(seg);
    st.dirtyCleaned = true;
    return;
  }
  if (e.type === "message.part") {
    const kind = d.kind === "reasoning" ? "reasoning" : "text";
    const text = String(d.text ?? "");
    const lastIdx = st.rawOut.length - 1;
    const last = lastIdx >= 0 ? st.rawOut[lastIdx] : undefined;
    const messageId = String(d.message_id ?? "");
    if (
      last &&
      (last.kind === "reasoning" || last.kind === "text") &&
      last.kind === kind &&
      last.messageId === messageId
    ) {
      const nextText = last.text + text;
      if (last.kind === "text") {
        const updated: Extract<FlowSegment, { kind: "text" }> = {
          kind: "text",
          key: last.key,
          text: nextText,
          messageId,
        };
        st.rawOut[lastIdx] = updated;
        const stripped = stripNotes(nextText);
        st.cleanedByRaw[lastIdx] = stripped ? { kind: "text", key: last.key, text: stripped, messageId } : null;
      } else {
        const updated: Extract<FlowSegment, { kind: "reasoning" }> = {
          kind: "reasoning",
          key: last.key,
          text: nextText,
          messageId,
        };
        st.rawOut[lastIdx] = updated;
        st.cleanedByRaw[lastIdx] = updated;
      }
    } else {
      if (kind === "text") {
        const seg: Extract<FlowSegment, { kind: "text" }> = { kind: "text", key: e.seq, text, messageId };
        st.rawOut.push(seg);
        const stripped = stripNotes(text);
        st.cleanedByRaw.push(stripped ? { kind: "text", key: e.seq, text: stripped, messageId } : null);
      } else {
        const seg: Extract<FlowSegment, { kind: "reasoning" }> = { kind: "reasoning", key: e.seq, text, messageId };
        st.rawOut.push(seg);
        st.cleanedByRaw.push(seg);
      }
    }
    st.dirtyCleaned = true;
    return;
  }
  if (e.type === "tool.state" && typeof d.call_id === "string" && !String(d.call_id).startsWith("prefetch")) {
    if (
      (typeof d.parent_call_id === "string" && d.parent_call_id) ||
      (typeof d.subagent_call_id === "string" && d.subagent_call_id)
    ) {
      return;
    }
    if (d.name === "report") {
      const reportText = extractReportText(d);
      const existingIdx = st.reports.get(d.call_id);
      if (existingIdx !== undefined) {
        const existing = st.rawOut[existingIdx] as Extract<FlowSegment, { kind: "report" }>;
        const updated: Extract<FlowSegment, { kind: "report" }> = {
          ...existing,
          ...(reportText ? { text: reportText } : {}),
          ...(Array.isArray(d.images) ? { images: d.images } : {}),
        };
        st.rawOut[existingIdx] = updated;
        st.cleanedByRaw[existingIdx] = updated;
        st.dirtyCleaned = true;
        return;
      }
      st.seen.add(d.call_id);
      const seg: Extract<FlowSegment, { kind: "report" }> = {
        kind: "report",
        key: e.seq,
        callId: d.call_id,
        text: reportText,
        ...(Array.isArray(d.images) ? { images: d.images } : {}),
      };
      st.reports.set(d.call_id, st.rawOut.length);
      st.rawOut.push(seg);
      st.cleanedByRaw.push(seg);
      st.dirtyCleaned = true;
      return;
    }
    if (st.seen.has(d.call_id)) return;
    st.seen.add(d.call_id);
    const seg: FlowSegment = { kind: "tool", key: e.seq, callId: d.call_id };
    st.rawOut.push(seg);
    st.cleanedByRaw.push(seg);
    st.dirtyCleaned = true;
  }
}

function sameSegment(a: FlowSegment, b: FlowSegment): boolean {
  if (a === b) return true;
  if (a.kind !== b.kind || a.key !== b.key) return false;
  if (a.kind === "text" && b.kind === "text") return a.text === b.text && a.messageId === b.messageId;
  if (a.kind === "reasoning" && b.kind === "reasoning") return a.text === b.text && a.messageId === b.messageId;
  if (a.kind === "tool" && b.kind === "tool") return a.callId === b.callId;
  if (a.kind === "message" && b.kind === "message") return a.callId === b.callId;
  if (a.kind === "report" && b.kind === "report")
    return a.callId === b.callId && a.text === b.text && a.images === b.images;
  if (a.kind === "window" && b.kind === "window") return a.detail === b.detail;
  if (a.kind === "group" && b.kind === "group") {
    return (
      a.callId === b.callId &&
      a.items.length === b.items.length &&
      a.items.every((item, i) => sameSegment(item, b.items[i]))
    );
  }
  return false;
}

const turnFlowCache = createFoldCache<TurnFlowAcc>();

function groupSegments(
  visible: readonly FlowSegment[],
  liveTail: boolean,
  isPinned?: (seg: GroupChildSegment) => boolean,
): FlowSegment[] {
  const grouped: FlowSegment[] = [];
  let run: GroupChildSegment[] = [];
  const flushRun = () => {
    if (run.length === 0) return;
    const tools = run.filter((s): s is Extract<GroupChildSegment, { kind: "tool" }> => s.kind === "tool");
    if (tools.length >= 2) {
      grouped.push({ kind: "group", key: tools[0].callId, callId: tools[0].callId, items: run });
    } else {
      grouped.push(...run);
    }
    run = [];
  };
  for (const seg of visible) {
    if ((seg.kind === "tool" || seg.kind === "reasoning") && !isPinned?.(seg)) {
      run.push(seg);
    } else {
      flushRun();
      grouped.push(seg);
    }
  }
  const tail = liveTail && run.at(-1)?.kind === "reasoning" ? run.pop() : undefined;
  flushRun();
  if (tail) grouped.push(tail);
  return grouped;
}

function stripNotesCached(st: TurnFlowAcc, raw: string): string {
  if (!raw.includes("<note")) return raw.trimEnd();
  const prev = st.pendingStrip;
  if (prev && prev.raw === raw) return prev.stripped;
  if (prev && raw.startsWith(prev.raw)) {
    const delta = raw.slice(prev.raw.length);
    const tailWindow = prev.raw.slice(-16);
    if (
      !delta.includes("<note") &&
      !delta.includes("</note") &&
      !delta.includes("`") &&
      !tailWindow.includes("<") &&
      !prev.raw.includes("<note kind=")
    ) {
      const stripped = (prev.stripped + delta).trimEnd();
      st.pendingStrip = { raw, stripped };
      return stripped;
    }
  }
  const stripped = stripNotes(raw);
  st.pendingStrip = { raw, stripped };
  return stripped;
}

export function turnFlow(events: DurableEvent[], options?: TurnFlowOptions): FlowSegment[] {
  if (events.length === 0) return [];
  const st = foldEvents(turnFlowCache, 16, events, createTurnFlowAcc, stepTurnFlowAcc);
  if (st.dirtyCleaned) {
    const cleaned: FlowSegment[] = [];
    for (const seg of st.cleanedByRaw) {
      if (seg) cleaned.push(seg);
    }
    st.cleanedOut = cleaned;
    st.dirtyCleaned = false;
    st.groupedCache.clear();
  }
  const pending = options?.pending;
  const liveTail = !!options?.liveTail;
  const isPinned = options?.isPinnedOutside;
  const baseKey = liveTail ? "live" : "settled";
  if (!isPinned && !pending) {
    const cached = st.groupedCache.get(baseKey);
    if (cached) return cached;
  }

  let grouped: FlowSegment[];
  // Keep completed segments cached during streaming when pending only appends/updates a text tail.
  const canFastAppendText =
    !!pending &&
    !isPinned &&
    !pending.reasoning &&
    !!pending.text &&
    (() => {
      const last = st.rawOut.at(-1);
      return !last || last.kind === "text" || last.kind === "report" || last.kind === "window";
    })();
  if (canFastAppendText && pending) {
    let base = st.groupedCache.get(baseKey);
    if (!base) {
      base = groupSegments(st.cleanedOut, liveTail);
      st.groupedCache.set(baseKey, base);
    }
    const last = st.rawOut.at(-1);
    const merge = last?.kind === "text" && last.messageId === pending.messageId;
    const raw = merge ? last.text + pending.text : pending.text;
    const text = stripNotesCached(st, raw);
    const dropLast = merge && !!st.cleanedByRaw.at(-1);
    grouped = dropLast ? base.slice(0, -1) : base.slice();
    if (text) grouped.push({ kind: "text", key: merge ? last.key : "live:text", messageId: pending.messageId, text });
  } else {
    let visible = st.cleanedOut;
    if (pending) {
      visible = [...visible];
      const last = st.rawOut.at(-1);
      for (const kind of ["reasoning", "text"] as const) {
        if (!pending[kind]) continue;
        const merge =
          last?.kind === kind && last.messageId === pending.messageId && !(kind === "text" && pending.reasoning);
        // A new step after a tool has a live-only separator. Keep real
        // newlines within a growing Markdown segment intact.
        const suffix = kind === "text" && last?.kind === "tool" ? pending.text.replace(/^\n/, "") : pending[kind];
        const raw = merge ? last.text + suffix : suffix;
        const text = kind === "text" ? stripNotesCached(st, raw) : raw;
        if (merge && st.cleanedByRaw.at(-1)) visible.pop();
        if (text) visible.push({ kind, key: merge ? last.key : "live:" + kind, messageId: pending.messageId, text });
      }
    }
    grouped = groupSegments(visible, liveTail, isPinned);
  }

  // Stabilize segment identities against previous grouped result so unchanged segments keep === identity.
  const prevKey = liveTail ? "prev:live" : "prev:settled";
  const prev = st.groupedCache.get(prevKey);
  if (prev) {
    for (let i = 0; i < grouped.length; i++) {
      if (i < prev.length && sameSegment(grouped[i], prev[i])) {
        grouped[i] = prev[i];
      }
    }
  }
  st.groupedCache.set(prevKey, grouped);
  if (!isPinned && !pending) st.groupedCache.set(baseKey, grouped);
  return grouped;
}
