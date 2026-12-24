import type { ApprovalInboxSnapshot } from "../features/approvals/approvals.ts";
import type { DeviceRow, PairInfo } from "../features/auth/pairing.ts";
import type { HistorySearchResult } from "../features/history/searchQuery.ts";
import type {
  AutomationDeleteResponse,
  AutomationInput,
  AutomationListResponse,
  AutomationRunResponse,
  AutomationSaveResponse,
  DaemonControlResponse,
  DaemonListResponse,
  JobCancelResponse,
  JobListResponse,
  LedgerUpdateResponse,
  SessionForkResponse,
} from "../features/inspector/types.ts";
import type { EvidenceAddress } from "../features/ledger/ledgerEvidence.ts";
import type { ProviderStatus } from "../features/providers/providerStatus.ts";
import type { RevertReply } from "../features/revert/revertFlow.ts";
import type { RunReceipt } from "../features/runs/receipt.ts";
import type { DecisionSettings } from "../features/settings/cards/decision.ts";
import type { McpConfig, McpStateResponse } from "../features/settings/cards/mcp.ts";
import type { ProviderSave } from "../features/settings/settingsSave.ts";
import type { CacheKeepaliveConfig } from "../features/usage/cacheKeepalive.ts";
import type { SystemHealthResponse } from "../features/usage/systemHealth.ts";
import type {
  ClaudeChannel,
  DurableEvent,
  FeaturePreset,
  HarnessFeatures,
  InitializeResult,
  ModelListResponse,
  ModelPoolItem,
  PermissionRule,
  ProviderDeleteResult,
  QuotaAutomationConfig,
  QuotaBucketStatus,
  RevertMode,
  SubagentItem,
  TeamBoard,
  Tier,
  TierBindingInfo,
  UltraDefaultTiers,
  UsageResult,
} from "../types.ts";
import type { SessionDirectory } from "./history.ts";

/** A long text is read in parts. */
export interface TextChunk {
  text: string;
  next_offset: number | null;
}

export interface NewSession {
  workspace_id: string;
  /** For a folder that is not a workspace yet. */
  workspace_path?: string;
  title: string;
  baseline_tier?: Tier;
  ultra?: boolean;
  inherit_auto_selection?: boolean;
  policy_id: string;
}

type AccountAction = "status" | "add" | "import" | "switch" | "delete" | "set_auto_rotate";

/** The account pools of both subscriptions answer the same questions. */
export type AccountMethod =
  `${"chatgpt" | "agy"}.${AccountAction}` | "chatgpt.set_fast_mode" | "agy.submit_code" | "agy.cancel_login";

type AccountMethods = Record<AccountMethod, (params?: Record<string, unknown>) => Record<string, unknown>>;

/**
 * The methods of the server that the page uses: what it sends and what it reads from the answer.
 * A field that older servers leave out is optional. An `unknown` answer is not read,
 * or its reader checks it field by field.
 */
export interface RpcMethods extends AccountMethods {
  initialize(params: {
    client: { name: string; version: string };
    protocol: { major: number; min_minor: number; max_minor: number };
    features: string[];
    client_instance_id: string;
  }): InitializeResult;
  "event.subscribe"(params: {
    session_ids: string[];
    include_global: boolean;
    mode: "resume" | "baseline";
    cursor?: object;
    baseline_checkpoint?: string;
  }): { subscription_key: string; mode: "resume" | "baseline"; cut_gseq: string };

  "session.list"(params: { limit?: number; after_gseq?: string }): SessionDirectory;
  "session.get"(params: { session_id: string; include?: "tower" }): {
    summary?: { subagent_count?: number };
    tower_summary?: unknown;
    view_revision: string;
  };
  "session.create"(params: NewSession): { session_id?: string; seq?: string };
  "session.update"(params: { session_id: string; expected_seq: string; patch: object }): { seq: string };
  "session.delete"(params: { session_id: string; expected_seq: string }): { deleted?: boolean; seq?: string };
  "session.fork"(params: { session_id: string; from_seq?: string; title?: string }): SessionForkResponse;
  "session.events"(params: {
    session_id: string;
    after_seq: string;
    before_seq?: string;
    limit?: number;
    bounded: true;
    view?: string;
    timeline_v1?: true;
    /** Starts with the newest turns and tells where the older ones end. */
    recent?: true;
  }): {
    events: DurableEvent[];
    through_seq: string;
    next_cursor: string | null;
    history_before_seq?: string | null;
  };
  "session.revert.preview"(params: { session_id: string; before_message_id: string; mode: RevertMode }): unknown;
  "session.revert"(params: {
    session_id: string;
    expected_seq: string;
    mode: RevertMode;
    before_message_id?: string;
    undo?: true;
  }): RevertReply;
  "session.subagents"(params: { session_id: string; limit: number; include_team_board?: true }): {
    items: SubagentItem[];
    team_board?: TeamBoard;
  };
  "session.subagent_stop"(params: { session_id: string; subagent_id: string }): unknown;

  "turn.send"(params: {
    session_id: string;
    content: { type: "text"; text: string }[];
    attachments?: string[];
    delivery: "queue" | "steer";
  }): unknown;
  /** Sent over HTTP, because Stop has to work without the socket. */
  "turn.interrupt"(params: { session_id: string; run_id: string }): unknown;
  "input.cancel"(params: { session_id: string; input_id: string }): { input_id: string; status: string };
  "prefetch.skip"(params: { session_id: string; call_id: string }): unknown;
  "permission.inbox"(): ApprovalInboxSnapshot;
  "permission.reply"(params: { permission_id: string; decision: string; rule?: PermissionRule }): unknown;

  "message.content"(params: {
    session_id: string;
    message_id: string;
    offset: number;
    limit?: number;
    field?: "reasoning";
  }): TextChunk;
  "tool.content"(params: { session_id: string; seq: string; offset: number }): TextChunk;
  "history.search"(params: { session_id: string; query: string; limit: number; cursor?: string }): HistorySearchResult;
  "pin.toggle"(params: { session_id: string; target_kind: string; target_id: string; pinned: boolean }): unknown;
  "ledger.evidence"(params: EvidenceAddress): unknown;
  "ledger.update"(params: {
    session_id: string;
    action?: "upsert" | "delete" | "pin";
    note_id?: string;
    kind?: string;
    task_key?: string;
    status?: string;
    content?: string;
    evidence_seq?: string;
    is_pinned?: boolean;
  }): LedgerUpdateResponse;

  "job.list"(params: { session_id?: string; include_finished?: boolean; limit?: number }): JobListResponse;
  "job.cancel"(params: { job_id: string; session_id?: string }): JobCancelResponse;
  "daemon.list"(params: { session_id?: string; workspace_id?: string }): DaemonListResponse;
  "daemon.control"(params: {
    daemon_id: string;
    action: "start" | "stop" | "restart" | "logs";
    session_id?: string;
    workspace_id?: string;
    cmd?: string;
    cwd?: string;
    tail_lines?: number;
  }): DaemonControlResponse;
  "automation.list"(): AutomationListResponse;
  "automation.save"(params: { automation: AutomationInput }): AutomationSaveResponse;
  "automation.delete"(params: { id: string }): AutomationDeleteResponse;
  "automation.run"(params: { id: string }): AutomationRunResponse;

  "usage.get"(params: { session_id?: string; refresh?: boolean }): Partial<UsageResult> & {
    quota_buckets?: QuotaBucketStatus[];
    refreshing?: boolean;
  };
  "usage.receipt"(params: { session_id: string; run_id: string }): RunReceipt;
  "system.health"(): SystemHealthResponse;

  "provider.list"(): { items: ProviderStatus[] };
  "provider.check"(params: { provider_id: string }): unknown;
  "provider.save"(params: { provider: ProviderSave }): unknown;
  "provider.delete"(params: { provider_id: string; force: boolean }): ProviderDeleteResult;
  "provider.set_context_window"(params: { provider_id: string; context_window: number | null }): unknown;
  "model.list"(params: { provider_id?: string; include_disabled: boolean }): ModelListResponse;
  "model.set_enabled"(params: {
    provider_id: string;
    model_id: string;
    enabled?: boolean;
    override?: { context_window?: number | null; max_output_tokens?: number | null };
  }): unknown;
  "tier.list"(params?: { workspace_id?: string }): {
    tiers: TierBindingInfo[];
    available_models: ModelPoolItem[];
    project_tiers?: TierBindingInfo[];
  };
  "tier.set"(
    params: Pick<TierBindingInfo, "tier" | "primary" | "fallback"> & {
      scope: "machine" | "project";
      id?: string;
    },
  ): unknown;

  "features.get"(params: { scope: "machine" } | { scope: "session"; id: string }): {
    features: HarnessFeatures;
    active_preset?: FeaturePreset;
    ultra_default_tiers?: UltraDefaultTiers;
    global_context_window?: number;
    default_max_output_tokens?: number | null;
  };
  "features.set"(
    params:
      | { scope: "session"; id: string; patch: Partial<HarnessFeatures> }
      | {
          scope: "machine";
          preset?: FeaturePreset;
          patch?: Partial<HarnessFeatures>;
          ultra_default_tiers?: UltraDefaultTiers;
          global_context_window?: number | null;
          default_max_output_tokens?: number | null;
        },
  ): unknown;
  "claude.channel.get"(): { channel: ClaudeChannel };
  "claude.channel.set"(params: { channel: ClaudeChannel }): { channel: ClaudeChannel };
  "cache.keepalive.get"(): { config: CacheKeepaliveConfig };
  "cache.keepalive.set"(params: { config: CacheKeepaliveConfig }): { config: CacheKeepaliveConfig };
  "quota.automation.get"(): { config: QuotaAutomationConfig };
  "quota.automation.set"(params: { config: QuotaAutomationConfig }): { config: QuotaAutomationConfig };
  "mcp.get"(): McpStateResponse;
  "mcp.set"(params: { config: McpConfig }): McpStateResponse;
  "mcp.reconnect"(params: { server?: string }): McpStateResponse;
  "decision.get"(): DecisionSettings;
  "decision.set"(params: { config: Partial<DecisionSettings>; api_key?: string }): DecisionSettings;
  "decision.key.delete"(params: { key_id: string }): DecisionSettings;
  "decision.warm"(): unknown;

  "device.pair.create"(params: { label: string; scopes: string[]; ttl_seconds: number }): PairInfo;
  "device.list"(): { items?: DeviceRow[] };
  "device.revoke"(params: { device_id: string }): unknown;
}

export type RpcMethod = keyof RpcMethods;
export type RpcArgs<M extends RpcMethod> = Parameters<RpcMethods[M]>;
export type RpcResult<M extends RpcMethod> = ReturnType<RpcMethods[M]>;
