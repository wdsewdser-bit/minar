import { backgroundJobsFromEvents } from "./stateCore.ts";
import type { DurableEvent } from "./types.ts";
import type { AutomationRecord, JobRecord } from "./workbenchTypes.ts";

/** Fallback projection for older backends without `job.list`. */
export function fallbackJobsFromEvents(events: DurableEvent[]): JobRecord[] {
  return backgroundJobsFromEvents(events).map((raw) => ({
    job_id: String(raw.job_id ?? ""),
    kind: String(raw.kind ?? "job"),
    state: String(raw.state ?? "running"),
    session_id: typeof raw.session_id === "string" ? raw.session_id : undefined,
    call_id: typeof raw.call_id === "string" ? raw.call_id : undefined,
    command: typeof raw.command_summary === "string" ? raw.command_summary : undefined,
    summary: typeof raw.output_summary === "string" ? raw.output_summary : undefined,
    exit_code: typeof raw.exit_code === "number" ? raw.exit_code : null,
  }));
}

/** Clean user-facing display name (replaces legacy internal default names without altering custom user titles). */
export function displayAutomationName(a: Pick<AutomationRecord, "name" | "template">): string {
  const raw = (a.name ?? "").trim();
  if (!raw || /^(auto[\s_-]*make\.?fun|make\.?fun.*)$/i.test(raw)) return "定时自动化任务";
  return raw;
}
