import { compareDecimal } from "./stateCore.ts";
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

export interface RunActivity {
  /** 当前在做什么 / What the run is doing now. */
  activity: string;
  /** 本回合最近一条事件的时间 / at_ms of the newest event in this run. */
  lastOutputAtMs: number | null;
}

const isChildTool = (d: Record<string, unknown>) =>
  (typeof d.parent_call_id === "string" && !!d.parent_call_id) || (typeof d.subagent_call_id === "string" && !!d.subagent_call_id);

/**
 * 按 run.started 之后的事件推断回合当前动作。tool.state、job.changed 常不带 run_id，
 * 所以按 seq 截取而不是按 run_id 过滤 / Infer the run's current activity from events after
 * its run.started; tool and job events often lack run_id, so slice by seq.
 */
export function runActivity(events: readonly DurableEvent[], runId: string | null | undefined, backgroundSubagents = 0): RunActivity {
  const start = runId ? [...events].reverse().find((e) => e.type === "run.started" && e.run_id === runId) : undefined;
  if (!start) return { activity: "等待模型响应", lastOutputAtMs: null };
  const after = events
    .filter((e) => compareDecimal(e.seq ?? "0", start.seq ?? "0") > 0)
    .sort((a, b) => compareDecimal(a.seq ?? "0", b.seq ?? "0"));
  const tools = new Map<string, { data: Record<string, unknown>; seq: string }>();
  const jobs = new Map<string, Record<string, unknown>>();
  let lastPart: DurableEvent | undefined;
  let lastToolSeq = "0";
  let lastAt: number | null = null;
  for (const e of after) {
    if (typeof e.at_ms === "number") lastAt = Math.max(lastAt ?? 0, e.at_ms);
    const d = (e.data ?? {}) as Record<string, unknown>;
    if (e.type === "message.part") lastPart = e;
    else if (e.type === "tool.state" && typeof d.call_id === "string" && !isChildTool(d)) {
      tools.set(d.call_id, { data: { ...(tools.get(d.call_id)?.data ?? {}), ...d }, seq: e.seq });
      lastToolSeq = e.seq;
    } else if (e.type === "job.changed" && typeof d.job_id === "string") {
      jobs.set(d.job_id, { ...(jobs.get(d.job_id) ?? {}), ...d });
    }
  }
  const foreground = [...tools.values()].filter((t) => t.data.state === "running" && t.data.background !== true);
  let activity: string;
  if (foreground.some((t) => t.data.name === "subagent")) activity = "等待子代理";
  else if (foreground.length > 0) {
    const name = String(foreground.at(-1)!.data.name ?? "");
    activity = `执行工具（${name ? toolDisplayName(name) : "工具"}）`;
  } else if (lastPart && compareDecimal(lastPart.seq, lastToolSeq) > 0) {
    activity = lastPart.data?.kind === "reasoning" ? "思考中" : "输出正文";
  } else {
    const runningJobs = [...jobs.values()].filter((j) => j.state === "running").length;
    const waits = [backgroundSubagents > 0 ? `${backgroundSubagents} 个子代理` : "", runningJobs > 0 ? `${runningJobs} 个后台作业` : ""].filter(Boolean);
    activity = waits.length > 0 ? `等待${waits.join("、")}` : "思考中";
  }
  return { activity, lastOutputAtMs: lastAt };
}

/** 主会话空闲但子代理还在跑 / Idle main session with background children. */
export function idleBackgroundNote(running: boolean, runningSubagents: number): string | null {
  return !running && runningSubagents > 0 ? `空闲 · ${runningSubagents} 个子代理在后台运行` : null;
}
