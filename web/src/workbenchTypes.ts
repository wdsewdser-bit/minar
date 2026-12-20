import type { InspectorTabId } from "./prefs.ts";
import type { ThinkingLevel } from "./types.ts";

export interface PinToggleResponse {
  session_id: string;
  target_kind: "message" | "file_slice" | "note";
  target_id: string;
  pinned: boolean;
  changed?: boolean;
  seq?: string;
}

export interface JobRecord {
  job_id: string;
  kind: string;
  state: string;
  session_id?: string;
  call_id?: string;
  command?: string;
  summary?: string;
  created_at_ms?: number;
  updated_at_ms?: number;
  exit_code?: number | null;
  checkpoint_id?: string | null;
  output_tail?: string;
}

export interface JobListResponse {
  jobs: JobRecord[];
}

export interface JobGetResponse {
  job: JobRecord;
}

export interface JobCancelResponse {
  job_id: string;
  cancelled: boolean;
  state: string;
}

export interface DaemonRecord {
  daemon_id: string;
  workspace_id: string;
  session_id?: string;
  cmd: string;
  state: string;
  pid?: number | null;
  port?: number | null;
  started_at_ms?: number | null;
  exit_code?: number | null;
}

export interface DaemonListResponse {
  daemons: DaemonRecord[];
}

export interface DaemonControlResponse {
  daemon?: DaemonRecord;
  ok?: boolean;
  daemon_id?: string;
  lines?: string[];
  truncated?: boolean;
}

export interface LedgerNoteRecord {
  id: string;
  kind: string;
  task_key?: string | null;
  status?: string | null;
  content: string;
  evidence_seq?: string | null;
  is_pinned: boolean;
  created_at_ms?: number;
  updated_at_ms?: number;
}

export interface LedgerGetResponse {
  session_id: string;
  notes: LedgerNoteRecord[];
  pins: {
    messages: string[];
    files: string[];
    notes: string[];
  };
}

export interface LedgerUpdateResponse {
  session_id: string;
  note?: LedgerNoteRecord | null;
  deleted?: boolean;
  seq?: string;
}

export interface SessionForkResponse {
  session_id: string;
  parent_session_id: string;
  forked_from_seq?: string;
  title?: string;
  workspace_id?: string;
  seq?: string;
}

export interface AutomationSchedule {
  kind: "hourly" | "interval" | "cron" | "manual";
  minutes?: number;
  expr?: string;
}

export interface AutomationStatus {
  running: number;
  next_run_at_ms?: number | null;
  last_run_at_ms?: number | null;
  latest_session?: { id: string; title?: string; at?: number } | string | null;
  last_error?: string | null;
}

export interface AutomationInput {
  id?: string;
  name: string;
  template: "generic" | "auto_makefun";
  enabled: boolean;
  schedule: AutomationSchedule;
  concurrency_limit: number;
  workspace_root?: string | null;
  prompt_template: string;
  completion_markers: string[];
  main_model?: string | null;
  main_effort?: ThinkingLevel | null;
  subagent_model?: string | null;
  subagent_effort?: ThinkingLevel | null;
  subagent_slots?: number | null;
  delivery_hook?: string | null;
}

export interface AutomationRecord extends AutomationInput {
  id: string;
  effective_root?: string | null;
  prompt_file?: string | null;
  status?: AutomationStatus;
}

export interface AutomationListResponse {
  automations: AutomationRecord[];
}

export interface AutomationSaveResponse {
  automation: AutomationRecord;
}

export interface AutomationDeleteResponse {
  id: string;
  deleted: boolean;
}

export interface AutomationRunResponse {
  id: string;
  session_id: string;
  input_id?: string;
  status: string;
}

export interface DiffLine {
  kind: "ctx" | "add" | "del";
  lineNo: string;
  text: string;
}

export interface DiffFileSummary {
  path: string;
  add: number;
  del: number;
  rev?: string;
  status?: "modified" | "added" | "deleted";
  lines: DiffLine[];
}

export interface CommandPaletteItem {
  id: string;
  label: string;
  hint?: string;
  category: "操作" | "检查器" | "会话" | "主题";
  keywords?: string;
  onSelect: () => void;
}

export type WorkbenchTab = InspectorTabId;
