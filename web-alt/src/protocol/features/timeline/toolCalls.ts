import type { DurableEvent } from "../../types.ts";

/** What the events of one tool call add up to. The fields depend on the tool, so each reader checks what it needs. */
export type ToolData = Record<string, unknown>;

/** A call without a state has just begun. A prefetch that came to a decision is over, whatever its last state says. */
export const isToolRunning = (tool: ToolData) => !tool.final && (tool.state ?? "running") === "running";
export const isToolFailed = (tool: ToolData) => !tool.final && tool.state === "failed";

/** How a subagent can end short of its goal. This says more than the state of the call, which got its result. */
const UNFINISHED = new Set<unknown>(["failed", "interrupted", "paused", "waiting"]);

export function subagentEventState(previous: ToolData, event: DurableEvent): ToolData {
  if (event.type === "subagent.started") return { name: "subagent", state: "running" };
  const { name, status, state } = event.data;
  const ended = event.type === "subagent.completed" || event.type === "subagent.failed";
  if ((ended || name === "subagent") && UNFINISHED.has(status)) return { name: "subagent", state: status };
  if (ended) {
    return { name: "subagent", state: state ?? (event.type === "subagent.completed" ? "completed" : "failed") };
  }
  // The actor may settle the dispatch tool call before or after the child finishes.
  if (previous.background === true && event.data.background !== true) return { state: previous.state };
  return {};
}

/** What a call does with subagents that are already there: list, wait, send or stop. A dispatch has no action, and a
 *  message to a subagent that has ended becomes a dispatch. */
export function childAction(tool: ToolData): string | undefined {
  if (tool.name !== "subagent" || tool.child_id) return undefined;
  const action = (tool.arguments as ToolData | undefined)?.action;
  return typeof action === "string" ? action : undefined;
}

/** A message belongs to the call that sent it. In the log of the subagent, which has no such call, it is a row of its
 *  own. */
function addMessage(calls: Map<string, ToolData>, message: ToolData) {
  const callId = String(message.call_id);
  const call = calls.get(callId);
  if (call) {
    calls.set(callId, { ...call, messages: [...((call.messages as ToolData[] | undefined) ?? []), message] });
  } else {
    const key = `message-${String(message.message_id)}`;
    calls.set(key, { ...message, name: "subagent.message", call_id: key });
  }
}

/** One prefetch card per input id. Some events carry only the call id, which is "prefetch-" and the input id. */
const prefetchKey = (d: ToolData) =>
  "prefetch-" + String(d.input_id ?? String(d.call_id ?? "").replace(/^prefetch-/, ""));

function mergePrefetch(calls: Map<string, ToolData>, e: DurableEvent) {
  const d = e.data as ToolData;
  const key = prefetchKey(d);
  const cur: ToolData = calls.get(key) ?? {
    name: "prefetch",
    call_id: d.call_id ?? key,
    phases: {} as Record<string, ToolData>,
  };
  if (e.type === "prefetch.timing") {
    if (d.action === "pass" && !cur.final) cur.final = { action: "pass", authoritative: true };
    else if (!calls.has(key)) return;
    if (typeof d.decision_api_ms === "number") cur.decision_api_ms = d.decision_api_ms;
    if (typeof d.resolved_path === "string") cur.resolved_path = d.resolved_path;
  }
  if (e.type === "prefetch.progress") {
    const phase = String(d.phase ?? "local");
    const phases = { ...(cur.phases as Record<string, ToolData>) };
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
  if (e.type === "prefetch.cost_estimate") cur.cost = (d.estimate as ToolData | undefined) ?? d;
  if (e.type === "prefetch.auto_off") cur.auto_off = d;
  calls.set(key, cur);
}

/** The state of every tool call, prefetch and model choice in these events, under an id that never changes. */
export function toolCalls(events: DurableEvent[]): Map<string, ToolData> {
  const calls = new Map<string, ToolData>();
  for (const e of events) {
    if (e.type === "tier.decision" && e.data.reason !== "explicit_selection") {
      calls.set(`tier-${String(e.data.input_id ?? e.gseq)}`, { name: "tier", ...e.data });
    }
    if (e.type.startsWith("prefetch.")) {
      // While the feature is off, every turn says so.
      if (e.data.reason_code !== "disabled") mergePrefetch(calls, e);
      continue;
    }
    if (e.type === "subagent.message") {
      addMessage(calls, e.data);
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
