import { count, t } from "../../i18n/translate.ts";
import { compareSeq } from "../../lib/seq.ts";
import { toolDisplayName } from "../../lib/toolNames.ts";
import { createFoldCache, type FoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { DurableEvent } from "../../types.ts";

/** What a turn does that reasons, or that has not said yet what it does. */
export const THINKING = t("Thinking");

/** A message sent from this page. */
export interface SentMark {
  atMs: number;
  /** The newest event of the session that this page knew when it sent. */
  afterSeq: string;
}

/**
 * When the wait in the status line began: the start of the run or, until that run starts, the send.
 * A run event newer than the send answers it. Sequence numbers decide that, because the browser clock
 * may be ahead of the server clock, and the wait would then outlive the run.
 */
export function waitingSinceMs(
  events: readonly DurableEvent[],
  runId: string | null | undefined,
  sent?: SentMark,
): number | null {
  let answered = false;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.type !== "run.started" && e.type !== "run.finished") continue;
    if (runId && e.type === "run.started" && e.run_id === runId) return e.at_ms;
    if (sent && compareSeq(e.seq, sent.afterSeq) > 0) answered = true;
    if (!runId) break;
  }
  return sent && !answered ? sent.atMs : null;
}

export interface RunActivity {
  /** What the run is doing now. */
  activity: string;
  /** at_ms of the newest output in this run, bookkeeping excluded. */
  lastOutputAtMs: number | null;
}

const isChildTool = (d: Record<string, unknown>) =>
  (typeof d.parent_call_id === "string" && !!d.parent_call_id) ||
  (typeof d.subagent_call_id === "string" && !!d.subagent_call_id);

/**
 * Infer the run's current activity from events after its run.started; tool and job events often lack run_id,
 * so slice by seq.
 */
interface RunActivityState {
  started: boolean;
  tools: Map<string, { data: Record<string, unknown>; seq: string }>;
  jobs: Map<string, Record<string, unknown>>;
  lastPart: DurableEvent | undefined;
  lastToolSeq: string;
  lastAt: number | null;
}

const beforeStart = (): RunActivityState => ({
  started: false,
  tools: new Map(),
  jobs: new Map(),
  lastPart: undefined,
  lastToolSeq: "0",
  lastAt: null,
});

const runActivityCaches = new Map<string, FoldCache<RunActivityState>>();

/** Bookkeeping that keeps arriving while a run only waits; not run output. */
const BOOKKEEPING_EVENTS = new Set(["cache.keepalive", "usage.recorded", "context.usage"]);

function applyRunActivityEvent(st: RunActivityState, e: DurableEvent): void {
  if (
    typeof e.at_ms === "number" &&
    !BOOKKEEPING_EVENTS.has(e.type) &&
    !(e.type === "provider.warning" && e.data?.code === "PROVIDER_RETRYING")
  ) {
    st.lastAt = Math.max(st.lastAt ?? 0, e.at_ms);
  }
  const d = (e.data ?? {}) as Record<string, unknown>;
  if (e.type === "message.part") st.lastPart = e;
  else if (e.type === "tool.state" && typeof d.call_id === "string" && !isChildTool(d)) {
    st.tools.set(d.call_id, { data: { ...(st.tools.get(d.call_id)?.data ?? {}), ...d }, seq: e.seq });
    st.lastToolSeq = e.seq;
  } else if (e.type === "job.changed" && typeof d.job_id === "string") {
    st.jobs.set(d.job_id, { ...(st.jobs.get(d.job_id) ?? {}), ...d });
  }
}

export function runActivity(
  events: readonly DurableEvent[],
  runId: string | null | undefined,
  backgroundSubagents = 0,
): RunActivity {
  if (!runId) return { activity: t("Waiting for the model"), lastOutputAtMs: null };
  let cache = runActivityCaches.get(runId);
  if (!cache) {
    if (runActivityCaches.size >= 8) {
      const firstKey = runActivityCaches.keys().next().value;
      if (firstKey !== undefined) runActivityCaches.delete(firstKey);
    }
    cache = createFoldCache();
    runActivityCaches.set(runId, cache);
  }
  const st = foldEvents(cache, 2, events, beforeStart, (state, e) => {
    if (e.type === "run.started" && e.run_id === runId) Object.assign(state, beforeStart(), { started: true });
    else if (state.started) applyRunActivityEvent(state, e);
  });
  if (!st.started) return { activity: t("Waiting for the model"), lastOutputAtMs: null };
  const foreground: { data: Record<string, unknown>; seq: string }[] = [];
  for (const tool of st.tools.values()) {
    if (tool.data.state === "running" && tool.data.background !== true) foreground.push(tool);
  }
  let activity: string;
  if (foreground.some((tool) => tool.data.name === "subagent")) activity = t("Waiting for subagents");
  else if (foreground.length > 0) {
    const name = String(foreground.at(-1)!.data.name ?? "");
    activity = t("Running {tool}", { tool: name ? toolDisplayName(name) : t("a tool") });
  } else if (st.lastPart && compareSeq(st.lastPart.seq, st.lastToolSeq) > 0) {
    activity = st.lastPart.data?.kind === "reasoning" ? THINKING : t("Writing the answer");
  } else {
    let runningJobs = 0;
    for (const j of st.jobs.values()) if (j.state === "running") runningJobs++;
    const waits = [
      backgroundSubagents > 0 ? count(backgroundSubagents, "{n} subagent", "{n} subagents") : "",
      runningJobs > 0 ? count(runningJobs, "{n} background job", "{n} background jobs") : "",
    ].filter(Boolean);
    activity = waits.length > 0 ? t("Waiting for {what}", { what: waits.join(t(", ")) }) : THINKING;
  }
  return { activity, lastOutputAtMs: st.lastAt };
}

export interface LiveThinkingProgress {
  thinkingTokens: number | null;
  lastLiveAtMs: number | null;
}

/** Extract live thinking token estimate and heartbeat time. */
export function liveThinkingProgress(
  liveBlocks: readonly { thinking_tokens?: number; updated_at_ms?: number }[],
): LiveThinkingProgress {
  let thinkingTokens: number | null = null;
  let lastLiveAtMs: number | null = null;
  for (const b of liveBlocks) {
    if (typeof b.thinking_tokens === "number" && b.thinking_tokens > 0) {
      thinkingTokens = Math.max(thinkingTokens ?? 0, b.thinking_tokens);
    }
    if (typeof b.updated_at_ms === "number" && b.updated_at_ms > 0) {
      lastLiveAtMs = Math.max(lastLiveAtMs ?? 0, b.updated_at_ms);
    }
  }
  return { thinkingTokens, lastLiveAtMs };
}

/** Format live thinking token hint for the status bar. */
export function formatThinkingTokensHint(
  activity: string | undefined,
  thinkingTokens: number | null | undefined,
): string {
  if (activity !== THINKING || typeof thinkingTokens !== "number" || thinkingTokens <= 0) return "";
  return t(" · about {tokens} tokens", { tokens: thinkingTokens.toLocaleString("en-US") });
}

/** Idle main session with background children. */
export function idleBackgroundNote(running: boolean, runningSubagents: number): string | null {
  return !running && runningSubagents > 0
    ? count(
        runningSubagents,
        "Idle · {n} subagent works in the background",
        "Idle · {n} subagents work in the background",
      )
    : null;
}
