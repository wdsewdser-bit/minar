import type { DurableEvent } from "../../types.ts";

export function subagentEventState(previous: Record<string, unknown>, event: DurableEvent): Record<string, unknown> {
  if (event.type === "subagent.started") return { name: "subagent", state: "running" };
  if (event.type === "subagent.completed" || event.type === "subagent.failed") {
    return {
      name: "subagent",
      state:
        event.data.status === "failed" || event.data.status === "interrupted" || event.data.status === "paused"
          ? event.data.status
          : (event.data.state ?? (event.type === "subagent.completed" ? "completed" : "failed")),
    };
  }
  if (
    event.data.name === "subagent" &&
    (event.data.status === "failed" || event.data.status === "interrupted" || event.data.status === "paused")
  ) {
    return { state: event.data.status };
  }
  // The actor may settle the dispatch tool call before or after the child finishes.
  if (previous.background === true && event.data.background !== true) return { state: previous.state };
  return {};
}

export type Rec = Record<string, unknown>;

/** 预取按 input_id 只建一张卡；兼容 call_id='prefetch-'+input_id / One prefetch card per input id. */
const prefetchKey = (d: Rec) => "prefetch-" + String(d.input_id ?? String(d.call_id ?? "").replace(/^prefetch-/, ""));

function mergePrefetch(calls: Map<string, Rec>, e: DurableEvent) {
  const d = e.data as Rec;
  const key = prefetchKey(d);
  const cur: Rec = calls.get(key) ?? { name: "prefetch", call_id: d.call_id ?? key, phases: {} as Record<string, Rec> };
  if (e.type === "prefetch.timing") {
    if (d.action === "pass" && !cur.final) cur.final = { action: "pass", authoritative: true };
    else if (!calls.has(key)) return;
    if (typeof d.decision_api_ms === "number") cur.decision_api_ms = d.decision_api_ms;
    if (typeof d.resolved_path === "string") cur.resolved_path = d.resolved_path;
  }
  if (e.type === "prefetch.progress") {
    const phase = String(d.phase ?? "local");
    const phases = { ...(cur.phases as Record<string, Rec>) };
    phases[phase] = { ...phases[phase], ...d };
    if (d.stages) cur.stages = d.stages;
    Object.assign(cur, {
      phases,
      phase,
      state: d.state ?? "running",
      skippable: d.skippable,
      started_at_ms: d.started_at_ms ?? cur.started_at_ms,
      duration_ms: d.duration_ms ?? cur.duration_ms,
      call_id: d.call_id ?? cur.call_id,
      rationale: d.rationale ?? cur.rationale,
    });
  }
  if (e.type === "prefetch.completed" || e.type === "prefetch.timeout") {
    cur.final = {
      ...d,
      action: e.type === "prefetch.timeout" ? (d.action ?? "skipped") : d.action,
      timeout: e.type === "prefetch.timeout",
    };
    cur.skippable = false;
    if (typeof d.duration_ms === "number" && cur.duration_ms === undefined) cur.duration_ms = d.duration_ms;
  }
  if (e.type === "prefetch.cost_estimate") cur.cost = (d.estimate as Rec | undefined) ?? d;
  if (e.type === "prefetch.auto_off") cur.auto_off = d;
  calls.set(key, cur);
}

/** The state of every tool call, prefetch and model choice in these events, under an id that never changes. */
export function toolCalls(events: DurableEvent[]): Map<string, Rec> {
  const calls = new Map<string, Rec>();
  for (const e of events) {
    if (e.type === "tier.decision" && e.data.reason !== "explicit_selection") {
      calls.set(`tier-${String(e.data.input_id ?? e.gseq)}`, { name: "tier", ...e.data });
    }
    if (e.type.startsWith("prefetch.")) {
      mergePrefetch(calls, e);
      continue;
    }
    if (
      e.type === "tool.state" &&
      ((typeof e.data.parent_call_id === "string" && e.data.parent_call_id) ||
        (typeof e.data.subagent_call_id === "string" && e.data.subagent_call_id))
    ) {
      continue;
    }
    if (
      (e.type === "tool.state" ||
        e.type === "subagent.started" ||
        e.type === "subagent.completed" ||
        e.type === "subagent.failed") &&
      typeof e.data.call_id === "string"
    ) {
      const previous = { ...calls.get(e.data.call_id) };
      if (e.data.replay_content_deferred === true || e.data.replay_content_deferred === false) {
        delete previous.output;
        delete previous.display;
        delete previous.error;
      }
      calls.set(e.data.call_id, {
        ...previous,
        ...e.data,
        ...subagentEventState(previous, e),
        ...(e.type === "tool.state" &&
        (e.data.replay_content_deferred !== undefined || "output" in e.data || "display" in e.data || "error" in e.data)
          ? {
              replayContent:
                e.data.replay_content_deferred === true ? { sessionId: e.stream_id, seq: e.seq } : undefined,
            }
          : {}),
      });
    }
  }
  return calls;
}

export const toolActivity = (events: DurableEvent[]) => [...toolCalls(events).values()];
