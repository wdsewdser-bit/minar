import type { HarnessRpcClient } from "./rpcCore.ts";
import { backgroundJobsFromEvents } from "./stateCore.ts";
import type { AutoMakefunSettings, DurableEvent } from "./types.ts";
import type {
  AutomationDeleteResponse,
  AutomationInput,
  AutomationListResponse,
  AutomationRecord,
  AutomationRunResponse,
  AutomationSaveResponse,
  DaemonControlResponse,
  DaemonListResponse,
  JobCancelResponse,
  JobListResponse,
  JobRecord,
  LedgerUpdateResponse,
  SessionForkResponse,
} from "./workbenchTypes.ts";

/** Strict capability check: only returns true when explicitly advertised and not failed as unsupported. */
export function supportsRpcMethod(
  advertisedMethods: readonly string[],
  unsupportedMethods: Readonly<Record<string, boolean>>,
  method: string,
): boolean {
  return advertisedMethods.includes(method) && !unsupportedMethods[method];
}

export function listJobsRpc(
  client: HarnessRpcClient,
  params: { session_id?: string; include_finished?: boolean; limit?: number } = {},
): Promise<JobListResponse> {
  return client.call<JobListResponse>("job.list", params);
}

export function cancelJobRpc(
  client: HarnessRpcClient,
  params: { job_id: string; session_id?: string },
): Promise<JobCancelResponse> {
  return client.mutate<JobCancelResponse>("job.cancel", params);
}

export function listDaemonsRpc(
  client: HarnessRpcClient,
  params: { session_id?: string; workspace_id?: string } = {},
): Promise<DaemonListResponse> {
  return client.call<DaemonListResponse>("daemon.list", params);
}

export function controlDaemonRpc(
  client: HarnessRpcClient,
  params: {
    daemon_id: string;
    session_id?: string;
    workspace_id?: string;
    action: "start" | "stop" | "restart" | "logs";
    cmd?: string;
    cwd?: string;
    tail_lines?: number;
  },
): Promise<DaemonControlResponse> {
  return client.mutate<DaemonControlResponse>("daemon.control", params);
}

export function updateLedgerRpc(
  client: HarnessRpcClient,
  params: {
    session_id: string;
    action?: "upsert" | "delete" | "pin";
    note_id?: string;
    kind?: string;
    task_key?: string;
    status?: string;
    content?: string;
    evidence_seq?: string;
    is_pinned?: boolean;
  },
): Promise<LedgerUpdateResponse> {
  return client.mutate<LedgerUpdateResponse>("ledger.update", params);
}

export function forkSessionRpc(
  client: HarnessRpcClient,
  params: {
    session_id: string;
    from_seq?: string;
    from_checkpoint_id?: string;
    title?: string;
  },
): Promise<SessionForkResponse> {
  return client.mutate<SessionForkResponse>("session.fork", params);
}

export function listAutomationsRpc(client: HarnessRpcClient): Promise<AutomationListResponse> {
  return client.call<AutomationListResponse>("automation.list", {});
}

export function saveAutomationRpc(
  client: HarnessRpcClient,
  automation: AutomationInput,
): Promise<AutomationSaveResponse> {
  return client.mutate<AutomationSaveResponse>("automation.save", { automation });
}

export function deleteAutomationRpc(client: HarnessRpcClient, id: string): Promise<AutomationDeleteResponse> {
  return client.mutate<AutomationDeleteResponse>("automation.delete", { id });
}

export function runAutomationRpc(
  client: HarnessRpcClient,
  params: { id: string; prompt_override?: string },
): Promise<AutomationRunResponse> {
  return client.mutate<AutomationRunResponse>("automation.run", params);
}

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

/** Fallback projection for older backends without `automation.list`. */
export function fallbackAutomationsFromMakefun(settings?: AutoMakefunSettings): AutomationRecord[] {
  if (!settings) return [];
  const ext = settings as AutoMakefunSettings & {
    running?: number;
    next_hour_ms?: number;
    latest?: { id: string; title: string; at: number };
  };
  return [
    {
      id: "auto_makefun",
      name: "定时自动化任务",
      template: "auto_makefun",
      enabled: Boolean(settings.enabled),
      schedule: { kind: "hourly" },
      concurrency_limit: settings.limit ?? 3,
      workspace_root: settings.root ?? null,
      effective_root: settings.effective_root ?? settings.root ?? null,
      prompt_template: ".auto/prompt.md",
      completion_markers: [],
      main_model: settings.main_model ?? null,
      main_effort: settings.main_effort ?? null,
      subagent_model: settings.subagent_model ?? null,
      subagent_effort: settings.subagent_effort ?? null,
      status: {
        running: ext.running ?? 0,
        next_run_at_ms: ext.next_hour_ms ?? null,
        latest_session: ext.latest ?? null,
        last_error: settings.last_skip ?? null,
      },
    },
  ];
}
