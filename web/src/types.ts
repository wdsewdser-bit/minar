export type DeviceScope = "read" | "send" | "approve" | "manage" | "exec";

export type Tier = "low" | "med" | "high" | "xhigh";

export type ThinkingLevel = "off" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent";

export type ToolSurfaceMode = "compact_2" | "classic_tools";

export type AntiSlumpMode = "subagent" | "borrow";
/** How large texts are drawn for a model. The letters have the same size in every style. */
export type PictureStyle = "roomy" | "standard" | "proportional" | "ditto" | "condensed" | "compact";

export type FeaturePreset = "ultra_saver" | "balanced" | "vanilla_classic";

export type RevertMode = "context_only" | "files_only" | "both";

export type PermissionDecision = "once" | "always" | "reject";

export interface HarnessFeatures {
  enable_browser: boolean;
  enable_web_search: boolean;
  enable_chat_image_preview: boolean;
  enable_turn_quota: boolean;
  enable_subagents: boolean;
  enable_mistake_notes: boolean;
  enable_prefetch: boolean;
  enable_rationale: boolean;
  enable_rewind_squash: boolean;
  enable_thinking_tail_strip: boolean;
  enable_silent_preflight: boolean;
  enable_tier2_preflight: boolean;
  enable_skeletal_handoff: boolean;
  enable_in_turn_handoff: boolean;
  enable_inline_notes: boolean;
  enable_anti_slump: boolean;
  anti_slump_mode: AntiSlumpMode;
  enable_bash_compress: boolean;
  targeted_verify: boolean;
  trace_bundling: boolean;
  proof_carrying_patch: boolean;
  receipt_facts: boolean;
  soft_gate: boolean;
  agy_resident: boolean;
  agy_gateway: boolean;
  compact_edit_ack: boolean;
  object_object_hint: boolean;
  numbered_experience: boolean;
  text_pictures: boolean;
  text_picture_models: string[];
  /** By model. The server chooses for a model that is not in it. */
  text_picture_styles: Record<string, PictureStyle>;
  program_pictures: boolean;
  handoff_pictures: boolean;
  image_ttl_turns: number;
  handoff_soft_remind_percent: number | null;
  handoff_force_percent: number | null;
  tool_surface_mode: ToolSurfaceMode;
}

export type SelectionStatus = "valid" | "provider_deleted";

export type ThinkingStatus = "returned" | "not_thought" | "text_unavailable" | "unknown";

export type ProviderClass = "claude-bridge" | "gpt" | "agy" | "custom_api";

export type ContextWindowSource = "model" | "provider" | "global";

export interface ContextUsage {
  /** Authoritative context epoch; absent on older servers. */
  epoch_no?: number | null;
  context_tokens: number | null;
  context_window: number | null;
  context_window_source?: ContextWindowSource;
  physical_window?: number | null;
  clamped?: boolean;
  used_percent: number | null;
  source: "reported_canonical" | "local_estimated" | "none";
  text_tokenizer_source?:
    | "open_ai_mapped"
    | "open_ai_proxy"
    | "gemma3_mapped"
    | "gemma3_proxy"
    | "claude_reconstructed"
    | "heuristic"
    | null;
  provider_id: string;
  model_id: string;
  observed_at_ms: number;
  settled?: boolean;
}

export type TurnQuotaReadings = Record<string, Record<string, unknown>>;

export interface TurnQuotaUpdate {
  session_id: string;
  pending: boolean;
  readings: TurnQuotaReadings;
}

export interface TurnUsageSummary {
  input_tokens: number;
  uncached_input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens?: number | null;
  cache_hit_rate: number;
}

export interface LifetimeUsageCounter {
  tokens: number | null;
  reported_attempts: number;
}

export type LifetimeTokenField =
  | "total_tokens"
  | "input_uncached"
  | "cache_read"
  | "cache_write"
  | "output"
  | "reasoning"
  | "cache_write_5m"
  | "cache_write_1h"
  | "cache_write_30m"
  | "cache_write_12h";

export interface LifetimeUsageBucket {
  coverage: { total: number; complete: number; partial: number; unknown: number };
  totals: Record<LifetimeTokenField, LifetimeUsageCounter>;
  cost: {
    usd: number | null;
    reported_attempts: number;
    stored_attempts: number;
    estimated_attempts: number;
    inferred_attempts: number;
    by_basis?: Record<string, number>;
  };
}

export interface LifetimeUsage extends LifetimeUsageBucket {
  version: 1;
  session_id: string;
  scope: "session_and_descendants";
  cost_basis: "stored_or_local_api_equivalent_not_invoice";
  by_model: Array<LifetimeUsageBucket & { provider_id: string | null; model_id: string | null }>;
}

export interface MessagePart {
  message_id: string;
  step_id: string;
  seq: string;
  kind: "text" | "reasoning";
  text?: string;
}

export interface CurrentProvider {
  provider_id: string;
  provider_class: ProviderClass;
  quota_bucket_ids: string[];
  cache_only: boolean;
  selection_status: SelectionStatus;
}

export interface ProviderDeleteResult {
  deleted: boolean;
  confirmation_required: boolean;
  references: Array<{
    kind: "tier" | "session";
    scope?: string;
    owner_id?: string;
    tier?: Tier;
    primary?: boolean;
    fallback?: boolean;
    session_id?: string;
    title?: string;
  }>;
  selection_status?: SelectionStatus;
}

export interface UsageResult {
  cache_keepalive?: CacheKeepaliveStatus | null;
  turn_quota?: TurnQuotaUpdate;
  quota_buckets: QuotaBucketStatus[];
  current_provider?: CurrentProvider;
  context_usage?: ContextUsage;
  context_usage_view_revision?: string;
  cache_ttl_remaining_ms: number | null;
  cache_backend?: string;
  /** Wave-2 server-side live cache status & activity telemetry. */
  cache_status?: CacheHealthStatus | string;
  cache_last_activity_ms?: number | null;
  cache_ttl_ms?: number | null;
  cache_expires_at_ms?: number | null;
  turn_running?: boolean;
  active_turn_usage?: TurnUsageSummary | null;
  /** Main requests of every turn in this session, including the running one. */
  session_usage?: TurnUsageSummary | null;
}

export type UltraRole = "main" | "lead" | "one_shot" | "resident" | "review";

export type UltraDefaultTiers = Record<UltraRole, Tier>;

export interface TierBindingTarget {
  selection_status?: SelectionStatus;
  provider_id: string;
  model_id: string;
  default_thinking: ThinkingLevel;
}

export interface TierBindingInfo {
  tier: Tier;
  primary: TierBindingTarget;
  fallback?: TierBindingTarget | null;
}

export interface ModelPrices {
  input: number;
  output: number;
  cache_read: number;
  cache_write_5m: number;
  cache_write_1h: number;
}

export interface ModelPoolItem {
  enabled?: boolean;
  provider_id: string;
  model_id: string;
  alias: string;
  display_name?: string;
  default_thinking: ThinkingLevel;
  supported_thinking_levels?: ThinkingLevel[];
  supports_vision: boolean;
  context_window: number;
  context_window_source?: ContextWindowSource;
  physical_window?: number | null;
  clamped?: boolean;
  context_window_override?: number | null;
  max_output_tokens: number;
  /**
   * Where the value comes from, strongest first: override (set per model), known (catalog or discovered),
   * default (global output limit).
   */
  max_output_source?: "override" | "known" | "default";
  max_output_override?: number | null;
  default_cache_ttl_secs?: number;
  prices?: ModelPrices;
  source?: "builtin" | "dynamic" | "override";
}

export interface ProviderWindowInfo {
  context_window: number | null;
  effective_window: number;
  source: "provider" | "global";
}

export interface ModelListResponse {
  items: ModelPoolItem[];
  global_context_window?: number;
  global_max_output_tokens?: number;
  provider_windows?: Record<string, ProviderWindowInfo>;
}

export interface Cursor {
  subscription_key: string;
  log_epoch: string;
  gseq: string;
}

export interface InitializeResult {
  server_instance_id: string;
  protocol: { major: number; minor: number };
  device: { id: string; scopes: DeviceScope[] };
  limits: { max_frame_bytes: number };
  capabilities: {
    methods: string[];
    ephemeral_blocks_v1?: boolean;
    live_block_delta_v1?: boolean;
    timeline_window_v1?: boolean;
    baseline_resume_v1?: boolean;
    baseline_compact_v1?: boolean;
    baseline_gzip_v1?: boolean;
  };
  log_epoch: string;
}

export interface AuthSessionInfo {
  device_id: string;
  scopes: DeviceScope[];
  csrf_token: string;
}

export interface LiveBlock {
  reasoning?: string;
  session_id: string;
  message_id: string;
  rev: string;
  text: string;
  role?: string;
  thinking_tokens?: number;
  updated_at_ms?: number;
}

export interface SessionLiveBlock extends LiveBlock {
  /** Durable event seq observed on the session when live output last advanced. */
  lastEventSeq?: string;
}

export type LiveFieldChange = { append: string } | { replace: string };

export interface LiveBlockDelta {
  session_id: string;
  message_id: string;
  base_rev: string;
  rev: string;
  text?: LiveFieldChange;
  reasoning?: LiveFieldChange;
  thinking_tokens?: number;
  updated_at_ms?: number;
}

export interface DurableEvent {
  event_id: string;
  stream_id: string;
  seq: string;
  gseq: string;
  type: string;
  event_version: number;
  at_ms: number;
  operation_id?: string;
  run_id?: string;
  data: Record<string, unknown>;
}

export interface SnapshotChunk {
  subscription_key: string;
  cut_gseq: string;
  chunk_index: string;
  history_before_seq?: string;
  baseline_checkpoint?: string;
  complete: boolean;
  timeline: DurableEvent[];
  live_blocks: LiveBlock[];
}

/** Metadata on input.enqueued/message.finalized for system-generated job completion inputs. */
export interface JobNotification {
  id: string;
  kind: string;
  job_id: string;
  job_kind: string;
  status: string;
  created_at: number;
  exit_code?: number;
  /** The start of what the job ran. */
  command?: string;
  /** The notices of several jobs come in one message; these are their texts. */
  jobs?: { summary?: string }[];
}

export interface TimelineMessage {
  notification?: JobNotification;
  thinkingStatus?: ThinkingStatus;
  parts?: MessagePart[];
  orderSource?: "durable_parts" | "legacy_aggregated";
  attachments?: UploadedAttachment[];
  attachmentDelivery?: string;
  rawThinkingTokens?: number;
  backend?: string;
  reasoning?: string;
  actualModel?: string;
  selectedModel?: string;
  run_id?: string;
  status?: string;
  failureReason?: string;
  /** Full text can be loaded with bounded RPC chunks. */
  contentDeferred?: boolean;
  /** Reasoning was truncated and can be loaded via RPC. */
  reasoningDeferred?: boolean;
  message_id: string;
  session_id: string;
  role: string;
  text: string;
  finalized: boolean;
  gseq?: string;
  seq?: string;
  rev?: string;
  at_ms?: number;
  extracted_notes?: string[];
}

/** A lasting rule narrower than the whole kind of operation: one command or one folder. */
export interface PermissionRule {
  directory?: string;
  command_prefix?: string;
}

export interface PendingPermission {
  permission_id: string;
  call_id: string;
  action: string;
  resources: string[];
  preview?: string;
  suggested_rule?: PermissionRule;
  expires_at_ms: number;
}

export interface LedgerNote {
  note_id: string;
  session_id: string;
  kind: string;
  task_key?: string;
  status?: string;
  content: string;
  evidence_seq?: string;
  evidence_status?: string;
  is_pinned: boolean;
  source: string;
}

export interface PinnedItem {
  target_kind: "message" | "file_slice" | "note";
  target_id: string;
  label?: string;
  pinned: boolean;
}

export interface QuotaWindow {
  id: string;
  used_percent?: number;
  reset_at_ms?: number | null;
  window_minutes?: number;
  source: string;
  observed_at_ms: number;
}

export interface QuotaBucketStatus {
  provider_class?: ProviderClass;
  stale?: boolean;
  observed_at_ms?: number | null;
  five_hour?: { used_percent: number | null; reset_at_ms: number | null; observed_at_ms: number | null };
  weekly?: { used_percent: number | null; reset_at_ms: number | null; observed_at_ms: number | null };
  unavailable_reason?: string;
  quota_bucket_id: string;
  provider_id: string;
  label: string;
  windows: QuotaWindow[];
  unknown_fields?: Record<string, unknown>;
}

export interface WorkspaceInfo {
  workspace_id: string;
  path_display: string;
  created_at_ms?: number;
  last_active_at_ms?: number;
  session_count?: number;
  /** Whether the directory still exists on disk. */
  exists?: boolean;
}

export interface SessionDirectoryItem {
  origin?: string | null;
  ultra?: boolean;
  session_id: string;
  workspace_id?: string;
  workspace_path?: string;
  title?: string;
  baseline_tier?: Tier;
  active_tier?: Tier;
  archived?: boolean;
  state?: string;
  seq?: string;
  created_at_ms?: number;
  updated_at_ms?: number;
  last_active_at_ms?: number;
  /** When the user last sent a message. */
  last_user_at_ms?: number | null;
  last_event_gseq?: string;
  active_run_id?: string | null;
}

export interface AutoTierSelection {
  tier_auto: boolean;
  effort_auto: boolean;
  baseline_tier: Tier;
  baseline_effort: ThinkingLevel;
}

export interface SubagentItem {
  child_id: string;
  name?: string;
  task_summary?: string;
  background?: boolean;
  call_id?: string;
  child_session: boolean;
  state: string;
  tier?: string;
  provider?: string;
  model?: string;
  actual_model?: string;
  thinking?: string;
  trigger?: string;
  trigger_reason?: string;
  brief?: string;
  readonly?: boolean;
  automatic?: boolean;
  started_at_ms?: number;
  finished_at_ms?: number;
  duration_ms?: number;
  timed_out?: boolean;
  partial?: boolean;
  error?: string;
  /** Readable failure reason from session.subagents. */
  failure_reason?: string | null;
  /** Finished but the result has not been delivered to the parent yet. */
  result_pending?: boolean;
  /** Whether the child could be resumed (no web RPC yet). */
  resumable?: boolean;
  /** Latest report of the child, computed by the server. */
  latest_report?: LatestReport | null;
}

export interface TeamUsageTokens {
  input: number | null;
  cache_read: number | null;
  cache_write: number | null;
  output: number | null;
  cost_usd: number | null;
}

export interface TeamUsageBucket extends TeamUsageTokens {
  attempts: (TeamUsageTokens & {
    id: string;
    request_key: string;
    child: string;
    label: string | null;
    provider: string | null;
    model: string | null;
    partial: boolean;
  })[];
}

export interface TeamBoard {
  usage?: { tiers: Record<string, TeamUsageBucket>; keeper: TeamUsageBucket };
  cards: {
    child: string;
    owner: string;
    label: string | null;
    task: string;
    job_state: string;
    resident_phase?: "running" | "standby" | "quota_paused" | "released";
    card_state: "running" | "ready_to_verify" | "needs_work" | "waiting" | "accepted";
    acceptance: { kind: "named_test"; command: string; cwd: string } | { kind: "judgment"; criterion: string };
    artifacts: string[];
    open_questions: { id: number; asker: string; owner: string; text: string }[];
  }[];
}

export interface LatestReport {
  text: string;
  images?: unknown[];
  at_ms?: number;
}

export interface SessionView {
  origin?: string | null;
  ultra?: boolean;
  ultraSeq?: string;
  subagentCount?: number;
  turnQuotaEnabled?: boolean;
  contextUsage?: ContextUsage;
  contextUsageSeq?: string;
  selectionStatus?: SelectionStatus;
  providerClass?: ProviderClass;
  autoTierSelection?: AutoTierSelection;
  policyId?: string;
  workspaceId?: string;
  workspacePath?: string;
  archived?: boolean;
  lastActivityAtMs?: number;
  /** Last user message time; drives sidebar order. */
  lastUserAtMs?: number;
  lastEventGseq?: string;
  session_id: string;
  title: string;
  baselineTier: Tier;
  activeTier: Tier;
  model?: string;
  thinking?: ThinkingLevel;
  explicitModel?: string | null;
  /** Last thinking level used per provider/model in this session. */
  thinkingByModel?: Record<string, string>;
  events: DurableEvent[];
  historyBeforeSeq?: string;
  seenGseqs: Record<string, true>;
  seenEventIds: Record<string, true>;
  /** Messages folded out of model context yet still shown. */
  foldedMessageIds?: string[];
  liveBlocks: Record<string, SessionLiveBlock>;
  messages: TimelineMessage[];
  activeRunId: string | null;
  lastSeq: string;
  pendingPermissions: PendingPermission[];
  ledgerNotes: LedgerNote[];
  claudeInTurnHandoff?: { enabled: boolean; transport: string; message?: string };
  pinnedItems: PinnedItem[];
  checkpoints: string[];
}

export interface ConnectionState {
  status: "disconnected" | "connecting" | "connected" | "error";
  serverInstanceId: string | null;
  logEpoch: string | null;
  device: { id: string; scopes: DeviceScope[] } | null;
  advertisedMethods: string[];
  unsupportedMethods: Record<string, boolean>;
  lastError: string | null;
}

export interface AppState {
  connection: ConnectionState;
  sessions: Record<string, SessionView>;
  workspaces: WorkspaceInfo[];
  activeSessionId: string | null;
  quotaBuckets: Record<string, QuotaBucketStatus>;
  cacheTtlRemainingMs: number | null;
  cacheTtlObservedAtMs: number | null;
  tiers: TierBindingInfo[];
  availableModels: ModelPoolItem[];
  features: HarnessFeatures;
  activePreset: FeaturePreset | null;
  notices: string[];
}

export type ClaudeChannel = "sdk" | "sdk_harness" | "interactive_cli";

export interface QuotaAutomationConfig {
  enabled: boolean;
  threshold_percent: number;
  credits_fallback: boolean;
}

export interface ChildNote {
  seq: string;
  content: string;
  taskKey?: string;
  status?: string;
  kind?: string;
}

export type CacheHealthStatus = "active_turn" | "warm" | "expired" | "unknown";

export interface CacheKeepaliveStatus {
  cache_metrics_note?: string;
  state?: string;
  reason?: string | null;
  ttl_secs?: number;
  ttl_source?: string;
  interval_secs?: number;
  interval_source?: string;
  count?: number;
  max_idle_keepalives?: number;
  next_at_ms?: number | null;
  background_active?: boolean;
  /** Wave-2 live cache telemetry fields from server / runtime. */
  last_activity_ms?: number | null;
  ttl_ms?: number | null;
  expires_at_ms?: number | null;
  remaining_ms?: number | null;
  turn_running?: boolean;
  cache_status?: CacheHealthStatus | string;
}

export interface UploadedAttachment {
  id: string;
  session_id: string;
  name: string;
  blob: { blake3: string; bytes: number; media_type: string };
  url?: string;
}
