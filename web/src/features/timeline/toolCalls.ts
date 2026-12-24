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
