import type { HarnessRpcClient } from "./rpcCore.ts";
import { backgroundJobsFromEvents, createWeakAppendCache, runWeakAppendCache } from "./stateCore.ts";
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
  DiffFileSummary,
  DiffLine,
  JobCancelResponse,
  JobGetResponse,
  JobListResponse,
  JobRecord,
  LedgerGetResponse,
  LedgerUpdateResponse,
  PinToggleResponse,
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

export function togglePinRpc(
  client: HarnessRpcClient,
  params: {
    session_id: string;
    expected_seq?: string;
    target_kind: "message" | "file_slice" | "note";
    target_id: string;
    pinned: boolean;
  },
): Promise<PinToggleResponse> {
  return client.mutate<PinToggleResponse>("pin.toggle", params);
}

export function listJobsRpc(
  client: HarnessRpcClient,
  params: { session_id?: string; include_finished?: boolean; limit?: number } = {},
): Promise<JobListResponse> {
  return client.call<JobListResponse>("job.list", params);
}

export function getJobRpc(
  client: HarnessRpcClient,
  params: { job_id: string; session_id?: string },
): Promise<JobGetResponse> {
  return client.call<JobGetResponse>("job.get", params);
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

export function getLedgerRpc(
  client: HarnessRpcClient,
  params: { session_id: string; kind?: string; task_key?: string; pinned_only?: boolean; limit?: number },
): Promise<LedgerGetResponse> {
  return client.call<LedgerGetResponse>("ledger.get", params);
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

export function deleteAutomationRpc(
  client: HarnessRpcClient,
  id: string,
): Promise<AutomationDeleteResponse> {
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
  return [{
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
  }];
}

function parseUnifiedDiffLines(diffText: string): { add: number; del: number; lines: DiffLine[] } {
  let add = 0;
  let del = 0;
  const lines: DiffLine[] = [];
  let lineNo = 1;
  for (const raw of diffText.split(/\r?\n/).slice(0, 120)) {
    const hunk = raw.match(/^@@\s+-\d+(?:,\d+)?\s+\+(\d+)/);
    if (hunk) {
      lineNo = Number(hunk[1]) || lineNo;
      continue;
    }
    if (raw.startsWith("+++") || raw.startsWith("---")) continue;
    if (raw.startsWith("+")) {
      add++;
      lines.push({ kind: "add", lineNo: String(lineNo++), text: raw.slice(1) });
    } else if (raw.startsWith("-")) {
      del++;
      lines.push({ kind: "del", lineNo: String(lineNo), text: raw.slice(1) });
    } else {
      lines.push({ kind: "ctx", lineNo: String(lineNo++), text: raw.startsWith(" ") ? raw.slice(1) : raw });
    }
  }
  return { add, del, lines };
}

/**
 * Extract file change summaries directly from session timeline events (file.changed / tool.state)
 * so the Workbench Diff tab always displays real modified files & diffs even without extra RPCs.
 */
function parseRunCodeAppliedChanges(d: Record<string, unknown>): Record<string, unknown>[] {
  const out = d.output;
  if (out && typeof out === "object" && !Array.isArray(out)) {
    const ac = (out as Record<string, unknown>).applied_changes;
    if (Array.isArray(ac)) return ac.filter((x): x is Record<string, unknown> => !!x && typeof x === "object");
  }
  const display = d.display && typeof d.display === "object" ? (d.display as Record<string, unknown>) : null;
  const candidates = [
    typeof out === "string" ? out : "",
    typeof display?.body === "string" ? display.body : "",
  ];
  for (const raw of candidates) {
    if (!raw || !raw.includes("applied_changes")) continue;
    try {
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      if (Array.isArray(parsed?.applied_changes)) {
        return parsed.applied_changes.filter((x): x is Record<string, unknown> => !!x && typeof x === "object");
      }
    } catch {
      // Truncated/non-JSON output; ignore.
    }
  }
  return [];
}

function normalizeChangePath(raw: string): string {
  const trimmed = raw.trim().replace(/\\/g, "/");
  return trimmed.startsWith("repo/") ? trimmed.slice(5) : trimmed;
}

interface DiffScan {
  byPath: Map<string, DiffFileSummary>;
  seenDiffChangeIds: Set<string>;
  /** Dropped by a file change only, so any other event hands back the same list. */
  files: DiffFileSummary[] | null;
}

const diffScanCache = createWeakAppendCache<DiffScan>();

function setDiffFile(scan: DiffScan, file: DiffFileSummary) {
  scan.byPath.set(file.path, file);
  scan.files = null;
}

export function extractDiffFilesFromEvents(events: readonly DurableEvent[]): DiffFileSummary[] {
  const scan = runWeakAppendCache(diffScanCache, events, 4, () => ({ byPath: new Map(), seenDiffChangeIds: new Set<string>(), files: null }), scanDiffEvent);
  return (scan.files ??= [...scan.byPath.values()]);
}

function scanDiffEvent(scan: DiffScan, ev: DurableEvent) {
  const { byPath, seenDiffChangeIds } = scan;
  const d = (ev.data ?? {}) as Record<string, unknown>;
  if (ev.type === "file.changed" || ev.type === "file_change.recorded" || ev.type === "file.change") {
    if (ev.type === "file.change" && d.phase !== "applied") return;
    const rawPath = String(d.path_display ?? d.path ?? d.path_key ?? "").trim();
    const path = ev.type === "file.change" ? normalizeChangePath(rawPath) : rawPath;
    if (!path) return;
    const changeId = typeof d.change_id === "string" ? d.change_id : "";
    const diffText = typeof d.diff === "string" ? d.diff : typeof d.unified_diff === "string" ? d.unified_diff : "";
    const hasDiff = !!diffText || Number(d.lines_added ?? 0) > 0 || Number(d.lines_removed ?? 0) > 0;
    if (changeId && hasDiff) {
      if (seenDiffChangeIds.has(changeId)) return;
      seenDiffChangeIds.add(changeId);
    }
    const parsed = diffText ? parseUnifiedDiffLines(diffText) : { add: Number(d.lines_added ?? 0) || 0, del: Number(d.lines_removed ?? 0) || 0, lines: [] };
    const rev = typeof d.after_blake3 === "string" ? d.after_blake3.slice(0, 8) : typeof d.rev_short === "string" ? d.rev_short : undefined;
    const prev = byPath.get(path);
    const status: DiffFileSummary["status"] =
      d.deleted || (d.after_blake3 === null && !!d.before_blake3) ? "deleted"
      : d.created || (ev.type === "file.change" && d.before_blake3 === null && !!d.after_blake3) ? "added"
      : prev?.status ?? "modified";
    setDiffFile(scan, {
      path,
      add: (prev?.add ?? 0) + parsed.add,
      del: (prev?.del ?? 0) + parsed.del,
      rev: rev ?? prev?.rev,
      status,
      lines: parsed.lines.length > 0 ? parsed.lines : (prev?.lines ?? []),
    });
    return;
  }
  if (ev.type === "tool.state" && (d.state === "completed" || d.state === "succeeded")) {
    const name = String(d.name ?? "");
    if (name === "run_code") {
      const changes = parseRunCodeAppliedChanges(d);
      for (const ch of changes) {
        const path = normalizeChangePath(String(ch.path ?? ch.path_display ?? ch.path_key ?? ""));
        if (!path) continue;
        const changeId = typeof ch.change_id === "string" ? ch.change_id : "";
        if (changeId && seenDiffChangeIds.has(changeId)) continue;
        if (changeId) seenDiffChangeIds.add(changeId);
        const diffText = typeof ch.unified_diff === "string" ? ch.unified_diff : typeof ch.diff === "string" ? ch.diff : "";
        const parsed = diffText
          ? parseUnifiedDiffLines(diffText)
          : { add: Number(ch.lines_added ?? 0) || 0, del: Number(ch.lines_removed ?? 0) || 0, lines: [] };
        const rev =
          typeof ch.after_rev_short === "string" ? ch.after_rev_short
          : typeof ch.after_blake3 === "string" ? ch.after_blake3.slice(0, 8)
          : undefined;
        const op = String(ch.operation ?? "");
        const prev = byPath.get(path);
        const status: DiffFileSummary["status"] =
          op === "delete" ? "deleted"
          : op === "create" || op === "add" ? (prev && prev.status !== "added" ? "modified" : "added")
          : prev?.status ?? "modified";
        setDiffFile(scan, {
          path,
          add: (prev?.add ?? 0) + parsed.add,
          del: (prev?.del ?? 0) + parsed.del,
          rev: rev ?? prev?.rev,
          status,
          lines: parsed.lines.length > 0 ? parsed.lines : (prev?.lines ?? []),
        });
      }
      return;
    }
    if (!["edit", "write", "delete", "fs.edit", "fs.write", "apply_patch"].includes(name)) return;
    const args = (d.arguments ?? d.input ?? {}) as Record<string, unknown>;
    const path = String(args.path ?? args.file_path ?? d.path ?? "").trim();
    if (!path) return;
    const oldStr = typeof args.old_string === "string" ? args.old_string : typeof args.old_text === "string" ? args.old_text : "";
    const newStr = typeof args.new_string === "string" ? args.new_string : typeof args.new_text === "string" ? args.new_text : typeof args.content === "string" ? args.content : "";
    const output = typeof d.output === "string" ? d.output : "";
    let parsed: { add: number; del: number; lines: DiffLine[] };
    if (output.includes("@@ ") && (output.includes("\n+") || output.includes("\n-"))) {
      parsed = parseUnifiedDiffLines(output);
    } else {
      const lines: DiffLine[] = [];
      const delLines = oldStr ? oldStr.split(/\r?\n/) : [];
      const addLines = newStr ? newStr.split(/\r?\n/) : [];
      const startLine = Number(args.start_line ?? args.line ?? 1) || 1;
      let ln = startLine;
      for (const l of delLines.slice(0, 40)) lines.push({ kind: "del", lineNo: String(ln++), text: l });
      ln = startLine;
      for (const l of addLines.slice(0, 40)) lines.push({ kind: "add", lineNo: String(ln++), text: l });
      parsed = { add: addLines.length, del: delLines.length, lines };
    }
    const prev = byPath.get(path);
    setDiffFile(scan, {
      path,
      add: (prev?.add ?? 0) + parsed.add,
      del: (prev?.del ?? 0) + parsed.del,
      rev: typeof d.rev_short === "string" ? d.rev_short : prev?.rev,
      status: name === "delete" ? "deleted" : name === "write" && !prev ? "added" : "modified",
      lines: parsed.lines.length > 0 ? parsed.lines : (prev?.lines ?? []),
    });
  }
}
