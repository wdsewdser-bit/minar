import { type AppendCacheEntry, compareDecimal, runAppendCache } from "./stateCore.ts";
import { toolDisplayName } from "./toolOutputCore.ts";
import type { DurableEvent } from "./types.ts";

/** 秒数转中文时长 / Seconds as a short Chinese duration. */
export function formatElapsed(seconds: number): string {
  const sec = Math.max(0, Math.floor(seconds));
  if (sec < 60) return `${sec} 秒`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min} 分 ${sec % 60} 秒`;
  return `${Math.floor(min / 60)} 小时 ${min % 60} 分`;
}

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
    if (sent && compareDecimal(e.seq, sent.afterSeq) > 0) answered = true;
    if (!runId) break;
  }
  return sent && !answered ? sent.atMs : null;
}

export interface RunActivity {
  /** 当前在做什么 / What the run is doing now. */
  activity: string;
  /** 本回合最近一条输出的时间，不含后台记账 / at_ms of the newest output in this run, bookkeeping excluded. */
  lastOutputAtMs: number | null;
}

const isChildTool = (d: Record<string, unknown>) =>
  (typeof d.parent_call_id === "string" && !!d.parent_call_id) ||
  (typeof d.subagent_call_id === "string" && !!d.subagent_call_id);

/**
 * 按 run.started 之后的事件推断回合当前动作。tool.state、job.changed 常不带 run_id，
 * 所以按 seq 截取而不是按 run_id 过滤 / Infer the run's current activity from events after
 * its run.started; tool and job events often lack run_id, so slice by seq.
 */
interface RunActivityState {
  startSeq: string | null;
  lastSeq: string;
  outOfOrder: boolean;
  tools: Map<string, { data: Record<string, unknown>; seq: string }>;
  jobs: Map<string, Record<string, unknown>>;
  lastPart: DurableEvent | undefined;
  lastToolSeq: string;
  lastAt: number | null;
}

const runActivityCaches = new Map<string, AppendCacheEntry<RunActivityState>[]>();

/** 后台记账事件，不算回合输出 / Bookkeeping that keeps arriving while a run only waits; not run output. */
const BOOKKEEPING_EVENTS = new Set(["cache.keepalive", "usage.recorded", "context.usage"]);

function applyRunActivityEvent(st: RunActivityState, e: DurableEvent): void {
  if (st.startSeq === null || compareDecimal(e.seq ?? "0", st.startSeq) <= 0) return;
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
  if (!runId) return { activity: "等待模型响应", lastOutputAtMs: null };
  let cache = runActivityCaches.get(runId);
  if (!cache) {
    if (runActivityCaches.size >= 8) {
      const firstKey = runActivityCaches.keys().next().value;
      if (firstKey !== undefined) runActivityCaches.delete(firstKey);
    }
    cache = [];
    runActivityCaches.set(runId, cache);
  }
  const st = runAppendCache(
    cache,
    events,
    2,
    (): RunActivityState => {
      let start: DurableEvent | undefined;
      for (let i = events.length - 1; i >= 0; i--) {
        const e = events[i];
        if (e.type === "run.started" && e.run_id === runId) {
          start = e;
          break;
        }
      }
      return {
        startSeq: start ? (start.seq ?? "0") : null,
        lastSeq: start ? (start.seq ?? "0") : "0",
        outOfOrder: false,
        tools: new Map(),
        jobs: new Map(),
        lastPart: undefined,
        lastToolSeq: "0",
        lastAt: null,
      };
    },
    (state, e) => {
      if (state.outOfOrder) return;
      if (e.type === "run.started" && e.run_id === runId) {
        state.startSeq = e.seq ?? "0";
        state.lastSeq = state.startSeq;
        state.tools.clear();
        state.jobs.clear();
        state.lastPart = undefined;
        state.lastToolSeq = "0";
        state.lastAt = null;
        return;
      }
      const seq = e.seq ?? "0";
      if (state.startSeq !== null && compareDecimal(seq, state.lastSeq) < 0) {
        state.outOfOrder = true;
        return;
      }
      if (compareDecimal(seq, state.lastSeq) > 0) state.lastSeq = seq;
      applyRunActivityEvent(state, e);
    },
  );
  if (st.outOfOrder && st.startSeq !== null) {
    // Fallback for out-of-order seq relative to gseq
    const after = events
      .filter((e) => compareDecimal(e.seq ?? "0", st.startSeq!) > 0)
      .sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
    st.tools.clear();
    st.jobs.clear();
    st.lastPart = undefined;
    st.lastToolSeq = "0";
    st.lastAt = null;
    for (const e of after) applyRunActivityEvent(st, e);
    st.outOfOrder = false;
  }
  if (st.startSeq === null) return { activity: "等待模型响应", lastOutputAtMs: null };
  const foreground: { data: Record<string, unknown>; seq: string }[] = [];
  for (const t of st.tools.values()) {
    if (t.data.state === "running" && t.data.background !== true) foreground.push(t);
  }
  let activity: string;
  if (foreground.some((t) => t.data.name === "subagent")) activity = "等待子代理";
  else if (foreground.length > 0) {
    const name = String(foreground.at(-1)!.data.name ?? "");
    activity = `执行工具（${name ? toolDisplayName(name) : "工具"}）`;
  } else if (st.lastPart && compareDecimal(st.lastPart.seq, st.lastToolSeq) > 0) {
    activity = st.lastPart.data?.kind === "reasoning" ? "思考中" : "输出正文";
  } else {
    let runningJobs = 0;
    for (const j of st.jobs.values()) if (j.state === "running") runningJobs++;
    const waits = [
      backgroundSubagents > 0 ? `${backgroundSubagents} 个子代理` : "",
      runningJobs > 0 ? `${runningJobs} 个后台作业` : "",
    ].filter(Boolean);
    activity = waits.length > 0 ? `等待${waits.join("、")}` : "思考中";
  }
  return { activity, lastOutputAtMs: st.lastAt };
}

export interface LiveThinkingProgress {
  thinkingTokens: number | null;
  lastLiveAtMs: number | null;
}

/** 提取实时流中的思考 token 估算与最新活跃时间戳 / Extract live thinking token estimate and heartbeat time. */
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

/** 格式化状态栏中的实时思考 token 提示 / Format live thinking token hint for the status bar. */
export function formatThinkingTokensHint(
  activity: string | undefined,
  thinkingTokens: number | null | undefined,
): string {
  if (activity !== "思考中" || typeof thinkingTokens !== "number" || thinkingTokens <= 0) return "";
  return ` · 约 ${thinkingTokens.toLocaleString("en-US")} tokens`;
}

/** 主会话空闲但子代理还在跑 / Idle main session with background children. */
export function idleBackgroundNote(running: boolean, runningSubagents: number): string | null {
  return !running && runningSubagents > 0 ? `空闲 · ${runningSubagents} 个子代理在后台运行` : null;
}
