import type { ThinkingLevel } from "../types.ts";

export interface ApprovalInboxSnapshot {
  as_of_ms: number;
  truncated: boolean;
  items: InboxSession[];
}

export interface PairInfo {
  code: string;
  pair_url: string | null;
  phone_entry_ready: boolean;
  lan_url?: string | null;
  expires_at_ms: number;
}

export interface DeviceRow {
  id: string;
  label: string;
  scopes: string[];
  created_at_ms: number;
  last_seen_ms?: number | null;
  revoked_at_ms?: number | null;
}

export interface HistorySearchResult {
  hits: HistorySearchHit[];
  next_cursor: string | null;
  through_seq: string;
  skipped_messages: number;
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

export type EvidenceAddress = { session_id: string; note_id: string; seq: string };

export interface ProviderModelCapability {
  supports_effort?: boolean;
  effort_levels?: string[];
  adaptive?: boolean;
  supports_vision?: boolean;
  display_name?: string;
  context_window?: number;
  default_cache_ttl_secs?: number;
  default_thinking?: ThinkingLevel;
  native_persistent?: boolean;
  /** This server also supports storing verified Persistent primary tier defaults. */
  native_persistent_tier?: boolean;
  /** The Responses adapter can send an explicit Astra Persistent effort. */
  responses_persistent?: boolean;
  effort_variants?: Partial<Record<ThinkingLevel, string>>;
  model_aliases?: string[];
}

export interface ProviderStatus {
  key_source?: "direct" | "env" | null;
  provider_id: string;
  kind: string;
  base_url: string;
  api_key_env: string;
  models_supplemental?: string[];
  custom_models?: string[];
  discover_models?: boolean;
  extra_body?: Record<string, unknown>;
  model_extra_body?: Record<string, unknown>;
  thinking_capabilities?: Record<string, ProviderModelCapability>;
  folded_models?: string[];
  resolved_model_capabilities?: Record<string, ProviderModelCapability>;
  models: string[];
  available: boolean;
  reason: string;
  checked_at_ms: number | null;
  connectivity?: "unchecked" | "reachable" | "unreachable";
  conversation_status?: "unverified" | "checking" | "unknown" | "ready" | "auth_invalid" | "unavailable";
  last_error?: string | null;
  models_source: string;
  models_error?: string | null;
  key_set: boolean;
  account?: string | null;
}

/** The file-restore part of a session.revert reply. */
export interface RevertReply {
  file_report?: {
    restored_paths?: string[];
    conflicts?: Array<{ path_display?: string }>;
    unrestored_paths?: string[];
    partial_io_error?: string | null;
    all_restored?: boolean;
  } | null;
  rejection?: { reason?: string; message?: string } | null;
}

export interface RunReceipt {
  version: 1;
  session_id: string;
  run_id: string;
  state: string;
  started_at_ms: number | null;
  ended_at_ms: number | null;
  scope: "main_requests_only";
  excluded_purposes: string[];
  coverage: { total: number } & Record<ReceiptAttemptStatus, number>;
  totals: Record<TokenField, { tokens: number | null; reported_attempts: number }>;
  diagnostics?: Diagnostics;
  attempts: ReceiptAttempt[];
  attempts_truncated: boolean;
}

export interface DecisionSettings {
  api_key_env: string;
  prefetch_backend: "low" | "gemini";
  prefetch_mode: "agent" | "local" | "low";
  prefetch_subagent_timeout_ms: number;
  prefetch_next?: boolean;
  early_stop?: boolean;
  auto_tier?: boolean;
  auto_tier_mode?: "tier" | "effort";
  auto_tier_shadow?: boolean;
  tier_upgrade_threshold?: number;
  tier_downgrade_threshold?: number;
  tier_slump_protection_turns?: number;
  tier_downgrade_confirmations?: number;
  early_stop_threshold?: number;
  early_stop_timeout_ms?: number;
  prefetch_cost_gate?: boolean;
  prefetch_prices?: Record<
    string,
    { input: number; output: number; cache_read: number; cache_write_5m: number; cache_write_1h: number }
  >;
  prefetch_auto_off_window?: number;
  prefetch_auto_off?: {
    active: boolean;
    window: number;
    samples: number;
    covered: number;
    redundant: number;
    miss: number;
    net: number;
    at_ms: number;
    reason: string;
  } | null;
  prefetch_locate: "local" | "low";
  prefetch_threshold: number;
  relevance_threshold: number;
  max_files: number;
  timeout_ms: number;
  keys?: Array<{
    index: number;
    suffix: string;
    status: string;
    exhausted_until_ms: number;
    cooldown_until_ms: number;
  }>;
  /** Stable deletable references (saved and environment keys). */
  saved_keys?: Array<{ key_id: string; source: "saved"; suffix: string }>;
  environment_keys?: Array<{ key_id: string; source: "environment"; name: string }>;
  configured: boolean;
  reason: string | null;
}

export interface McpConfig {
  eager_tool_definitions?: boolean;
  servers: Record<string, McpServerConfig>;
}

export interface McpStateResponse {
  config: McpConfig;
  runtime: McpRuntimeState;
  /** Why the stored settings cannot be read. No server runs then. */
  config_error?: string;
}

export interface CacheKeepaliveConfig {
  enabled: boolean;
  max_idle_keepalives: number;
  subagent_max_idle_keepalives: number;
  min_prefix_tokens: number;
  max_consecutive_failures: number;
  max_rate_limit_percent: number;
  keepalive_interval_secs?: number | null;
  providers: Record<string, number>;
  models: Record<string, Record<string, number>>;
  provider_keepalive_intervals?: Record<string, number>;
  model_keepalive_intervals?: Record<string, Record<string, number>>;
  provider_max_idle_keepalives: Record<string, number>;
  model_max_idle_keepalives: Record<string, Record<string, number>>;
}

export interface SystemHealthResponse {
  ok: boolean;
  observed_at_ms?: number;
  backend_commit?: string | null;
  frontend_commit?: string | null;
  server_instance_id?: string | null;
  disks?: SystemHealthDisksRaw | null;
  database?: SystemHealthDatabaseRaw | null;
  hot_deploy_ready?: boolean;
  hot_draining?: boolean;
  hot_deploy_blockers?: string[];
  running_background_jobs?: number;
  running_daemons?: number;
  running_subagents?: number;
  active_turns?: number;
  active_sessions?: number;
}

export interface InboxSession {
  session_id: string;
  title: string;
  pending_count: number;
  next_expires_at_ms: number;
}

export interface HistorySearchHit {
  message_id: string;
  seq: string;
  role: "user" | "assistant";
  at_ms: number;
  snippet: string;
  match_start: number;
  match_end: number;
  /** The message was folded by a context action; this is not the session's archive flag. */
  archived: boolean;
}

export type TokenField =
  | "input_uncached"
  | "cache_read"
  | "cache_write"
  | "cache_write_5m"
  | "cache_write_1h"
  | "cache_write_30m"
  | "cache_write_12h"
  | "output"
  | "reasoning";

export type ReceiptAttemptStatus = "complete" | "partial" | "unknown";

type ReceiptRoute = { provider_id: string; model_id: string };

export interface ReceiptAttempt {
  request_key: string;
  observed_at_ms: number | null;
  status: ReceiptAttemptStatus;
  requested_route: ReceiptRoute | null;
  effective_route: (ReceiptRoute & { kind: string; route: string; billing_profile: string }) | null;
  tokens: Record<TokenField, number | null>;
  service_tier: string | null;
  requested_service_tier: string | null;
}

export type SampleClass =
  "read" | "edit" | "execute" | "verify" | "ledger" | "handoff" | "other" | "mixed" | "no_tool" | "unknown";

export type MarkKind = "window" | "advice" | "hint" | "cooldown";

export interface ResponseSample {
  key: string;
  at_ms: number;
  duration_ms: number | null;
  timing: "dispatch" | "stream";
  class: SampleClass | null;
  batch: number | null;
  input: number | null;
  read: number | null;
  write: number | null;
  output: number | null;
  estimated_usd: number | null;
  basis: string | null;
}

export interface Diagnostics {
  version: 1;
  rows_with_ids: number;
  balanced_rows: number;
  truncated: boolean;
  samples: ResponseSample[];
  marks: { kind: MarkKind; at_ms: number }[];
  marks_truncated: boolean;
}

export interface McpServerConfig {
  enabled: boolean;
  command: string;
  args: string[];
  env: Record<string, string>;
  cwd?: string;
  timeout_secs: number;
  allowed_tools: string[];
  blocked_tools: string[];
}

export type McpConnectionState = "disabled" | "connecting" | "connected" | "disconnected" | "error";

export interface McpServerStatus {
  name: string;
  enabled: boolean;
  state: McpConnectionState;
  error?: string;
  tool_count: number;
  tools: string[];
  instructions?: string;
  pid?: number;
}

export interface McpToolInfo {
  server: string;
  name: string;
  qualified_name: string;
  description: string;
  read_only_hint?: boolean;
  destructive_hint?: boolean;
}

export interface McpRuntimeState {
  servers: McpServerStatus[];
  catalog_fingerprint: string;
  tools: McpToolInfo[];
}

export interface SystemHealthVolumeRaw {
  label: string;
  role: string;
  path?: string;
  free_bytes: number;
  total_bytes: number;
  used_bytes?: number;
  used_percent?: number;
  status: "ok" | "warning" | "critical" | string;
}

export interface SystemHealthDisksRaw {
  warn_threshold_bytes?: number;
  fail_closed_threshold_bytes?: number;
  warning_below_threshold?: boolean;
  fail_closed?: boolean;
  volumes?: SystemHealthVolumeRaw[];
}

export interface SystemHealthDatabaseRaw {
  db_bytes?: number;
  wal_bytes?: number;
  shm_bytes?: number;
  schema_version?: number;
  read_pool_size?: number;
  rpc_read_slots_available?: number;
}

/** What provider.save stores; a field that is left out keeps the server's default. */
export interface ProviderSave {
  id: string;
  kind: string;
  base_url: string;
  models: string[];
  /** Name of the environment variable; empty while the key itself is stored. */
  api_key_env: string;
  api_key?: string;
  custom_models: string[];
  discover_models?: boolean;
  extra_body?: Record<string, unknown>;
  model_extra_body?: Record<string, unknown>;
}
