import type { JobRecord } from "../../rpc/wire.ts";
import { backgroundJobsFromEvents } from "../../state/selectors.ts";
import type { DurableEvent } from "../../types.ts";

export const isActiveJob = (job: Pick<JobRecord, "state">) => job.state === "running" || job.state === "queued";

/** The jobs as the events of the session tell them, for a list that is not loaded and for servers without `job.list`. */
export function jobsFromEvents(events: DurableEvent[]): JobRecord[] {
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
