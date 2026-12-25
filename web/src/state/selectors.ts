import { serverText } from "../i18n/serverText.ts";
import { t } from "../i18n/translate.ts";
import { compareSeq } from "../lib/seq.ts";
import type { NewSession } from "../rpc/methods.ts";
import type {
  AppState,
  ContextUsage,
  DurableEvent,
  QuotaBucketStatus,
  SessionLiveBlock,
  SessionView,
  Tier,
  UsageResult,
} from "../types.ts";
import { PRESET_FEATURES } from "./features.ts";
import { createFoldCache, foldEvents } from "./foldEvents.ts";

// Only transient banners are bounded; never evict durable notification turns or approvals.
export const NOTICE_LIMIT = 5;

export function pushNotice(notices: string[], message: string) {
  return notices.includes(message) ? notices : [...notices.slice(1 - NOTICE_LIMIT), message];
}

export function blockerSummary(reason: unknown): string | undefined {
  const prefix = "needs_human: ";
  return typeof reason === "string" && reason.startsWith(prefix) ? reason.slice(prefix.length) || undefined : undefined;
}

export function safetyBlockReason(reason: unknown): string | undefined {
  const prefix = "safety_block: ";
  return typeof reason === "string" && reason.startsWith(prefix) ? reason.slice(prefix.length) || undefined : undefined;
}

/** Automatic safety-retry warnings shown in the turn, not in the alert bar. */
export const SAFETY_RETRY_CODES: ReadonlySet<string> = new Set(["SAFETY_BLOCK_RETRY", "SAFETY_BLOCK_RETRY_EXHAUSTED"]);

export function isMethodUnsupported(
  advertisedMethods: string[],
  unsupportedMethods: Record<string, boolean>,
  method: string,
): boolean {
  if (unsupportedMethods[method]) return true;
  if (advertisedMethods.length > 0 && !advertisedMethods.includes(method)) return true;
  return false;
}

const backgroundJobsCache = createFoldCache<{
  jobs: Map<string, Record<string, unknown>>;
  out: Record<string, unknown>[];
}>();

/** The background panel merges partial job transitions in durable order. */
export function backgroundJobsFromEvents(events: DurableEvent[]): Record<string, unknown>[] {
  return foldEvents(
    backgroundJobsCache,
    4,
    events,
    () => ({ jobs: new Map(), out: [] }),
    (st, { type, data }) => {
      if (type === "job.changed" && data.background === true && typeof data.job_id === "string") {
        st.jobs.set(data.job_id, { ...st.jobs.get(data.job_id), ...data });
        st.out = [...st.jobs.values()].reverse();
      }
    },
  ).out;
}

export function currentQuotaBuckets(usage: UsageResult) {
  const ids = new Set(usage.current_provider?.quota_bucket_ids ?? []);
  return usage.quota_buckets.filter((b) => ids.has(b.quota_bucket_id));
}

function isReportedContextUsage(usage?: ContextUsage | null): boolean {
  return usage?.source === "reported_canonical" && (usage.context_tokens ?? 0) > 0;
}

// A provisional reading can increase the meter, but only a settled reading may lower it.
export function canApplyContextUsage(current: ContextUsage | null | undefined, incoming: ContextUsage): boolean {
  if (incoming.source === "reported_canonical" && !isReportedContextUsage(incoming)) return false;
  if (
    incoming.settled ||
    !current ||
    !isReportedContextUsage(current) ||
    current.provider_id !== incoming.provider_id ||
    current.model_id !== incoming.model_id
  )
    return true;
  return isReportedContextUsage(incoming) && incoming.context_tokens! >= current.context_tokens!;
}

/** Normal-flow progress codes; not warnings. */
export const INFO_PROVIDER_CODES: ReadonlySet<string> = new Set([
  "AGY_HANDOFF_REBUILD",
  "AGY_ROUTE_SWITCH",
  "AGY_STARTING",
  "MODEL_SWITCH_CONTEXT_REBUILT",
  "PROVIDER_RETRYING",
  "REWIND_RECOVERED",
  "REWIND_SQUASH_SKIPPED",
  "SAFETY_BLOCK_RETRY",
  "SAFETY_BLOCK_RETRY_EXHAUSTED",
]);

const isRewindRecoveredWarning = (data: Record<string, unknown>): boolean =>
  data.code === "REWIND_RECOVERED" ||
  (typeof data.message === "string" && /REWIND_RECOVERED|Squash.*上下文|Squash.*prefix/.test(data.message));

const isContextPrefixRebuildWarning = (data: Record<string, unknown>): boolean =>
  data.code === "BACKEND_CONTEXT_RESET" &&
  typeof data.message === "string" &&
  /^A new Claude session starts with the context so far|闪回不可用或抽骨换窗/.test(data.message);

const backendNoticesCache = createFoldCache<{
  fixed: string[];
  pendingAutoHandoff: DurableEvent | undefined;
  out: string[];
}>();

/** Runs cut short by a restart or a crashed session are stored as cancelled, though nobody stopped them. */
const INTERRUPTED = new Set<unknown>([
  "Interrupted by a restart of the server; it can be tried again",
  "The session was interrupted unexpectedly; it can be tried again",
  // Before version 1.0.
  "宿主重启中断，可重试",
  "会话意外中断，可重试",
]);
export const wasInterrupted = (reason: unknown): boolean => INTERRUPTED.has(reason);

export function eventNoticeMessage(event: DurableEvent): string | null {
  const data = event.data ?? {};
  if (event.type === "context.handoff_advised" && data.source !== "claude_sdk")
    return String(data.message ?? `Context handoff: ${data.level}`);
  if (event.type === "context.bridge_handoff_failed")
    return t("The new window failed: {error}", { error: serverText(String(data.message ?? t("unknown error"))) });
  if (event.type === "context.bridge_auto_handoff_skipped") return data.message ? String(data.message) : null;
  if (event.type === "context.bridge_handoff_mode" && data.enabled === false)
    return String(data.message ?? t("New windows inside a Claude turn are off"));
  if (event.type === "provider.warning") {
    if (
      INFO_PROVIDER_CODES.has(String(data.code ?? "")) ||
      isRewindRecoveredWarning(data) ||
      isContextPrefixRebuildWarning(data)
    )
      return null;
    if (data.code === "TURN_PERSIST_SKIPPED") return `TURN_PERSIST_SKIPPED: ${String(data.message ?? "")}`;
    return String(data.message ?? data.code ?? "Provider warning");
  }
  if (
    event.type === "run.finished" &&
    (data.status === "failed" || data.status === "uncertain" || wasInterrupted(data.reason))
  ) {
    return data.status === "failed" && (blockerSummary(data.reason) || safetyBlockReason(data.reason))
      ? null
      : String(data.reason ?? "Backend request failed");
  }
  return null;
}

/**
 * Warnings and failures of the backend look the same live and after a replay; routine notices never become
 * warnings.
 */
export function backendNotices(events: DurableEvent[]): string[] {
  return foldEvents(
    backendNoticesCache,
    4,
    events,
    () => ({ fixed: [], pendingAutoHandoff: undefined, out: [] }),
    (st, event) => {
      let dirty = false;
      const notice = eventNoticeMessage(event);
      if (notice !== null) {
        const fixed = pushNotice(st.fixed, notice);
        dirty = fixed !== st.fixed;
        st.fixed = fixed;
      }
      if (event.type === "context.bridge_auto_handoff_planned") {
        st.pendingAutoHandoff = event;
        dirty = true;
      } else if (
        st.pendingAutoHandoff &&
        (event.type === "run.started" ||
          event.type === "input.enqueued" ||
          (event.type === "context.bridge_auto_handoff_cancelled" && event.run_id === st.pendingAutoHandoff.run_id))
      ) {
        st.pendingAutoHandoff = undefined;
        dirty = true;
      }
      if (dirty) {
        st.out = st.pendingAutoHandoff
          ? [
              ...st.fixed,
              String(
                st.pendingAutoHandoff.data?.message ?? t("A new window starts. A message within 5 seconds stops it."),
              ),
            ]
          : [...st.fixed];
      }
    },
  ).out;
}

export function latestLiveBlockSeq(blocks: readonly SessionLiveBlock[]): string | undefined {
  let best: string | undefined;
  for (const b of blocks) {
    if (b.lastEventSeq && (!best || compareSeq(b.lastEventSeq, best) > 0)) {
      best = b.lastEventSeq;
    }
  }
  return best;
}

/** What the running turn is doing, for the thinking line; gone when the turn ends or writes again. */
export function runPhaseLabel(
  events: DurableEvent[],
  activeRunId: string | null,
  hasLiveBlocks = false,
  latestLiveEventSeq?: string,
): string | null {
  if (!activeRunId) return null;
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    if (event.run_id && event.run_id !== activeRunId) continue;
    if (event.type === "run.started" && event.run_id === activeRunId) return null;
    if (
      event.type === "message.part" ||
      event.type === "tool.state" ||
      (event.type === "message.finalized" && String(event.data?.role ?? "assistant") !== "user")
    ) {
      return null;
    }
    if (event.type === "provider.warning") {
      if (event.data?.code === "AGY_STARTING") {
        return hasLiveBlocks ? null : t("AGY is starting");
      }
      if (isRewindRecoveredWarning((event.data ?? {}) as Record<string, unknown>)) {
        return hasLiveBlocks ? null : t("The session was rebuilt with the earlier context");
      }
      if (event.data?.code === "MODEL_SWITCH_CONTEXT_REBUILT") {
        return hasLiveBlocks ? null : t("The model was changed and the session rebuilt");
      }
      if (isContextPrefixRebuildWarning((event.data ?? {}) as Record<string, unknown>)) {
        return hasLiveBlocks ? null : t("A new session started with the context so far");
      }
      if (event.data?.code === "AGY_HANDOFF_REBUILD") {
        return hasLiveBlocks ? null : t("The context of the AGY session was rebuilt");
      }
      if (event.data?.code === "AGY_ROUTE_SWITCH") {
        return hasLiveBlocks ? null : t("The AGY route was changed and the context rebuilt");
      }
      if (event.data?.code === "PROVIDER_RETRYING") {
        if (latestLiveEventSeq && compareSeq(latestLiveEventSeq, event.seq) >= 0) {
          return null;
        }
        const msg = typeof event.data?.message === "string" ? event.data.message.trim() : "";
        if (msg) return msg;
        const attempt = typeof event.data?.attempt === "number" ? event.data.attempt : 1;
        const max = typeof event.data?.max_retries === "number" ? event.data.max_retries : attempt;
        return t("The provider is tried again ({attempt} of {max})", { attempt, max });
      }
    }
  }
  return null;
}

export function createEmptySession(sessionId: string, title?: string): SessionView {
  return {
    session_id: sessionId,
    title: title ?? "",
    baselineTier: "med",
    activeTier: "med",
    events: [],
    seenGseqs: {},
    seenEventIds: {},
    liveBlocks: {},
    messages: [],
    activeRunId: null,
    lastSeq: "0",
    pendingPermissions: [],
    ledgerNotes: [],
    pinnedItems: [],
    checkpoints: [],
  };
}

export function sessionSortAtMs(
  s: Pick<SessionView, "lastUserAtMs" | "lastActivityAtMs"> | undefined,
): number | undefined {
  return s?.lastUserAtMs ?? s?.lastActivityAtMs;
}

export function sortSessions(sessions: SessionView[]): SessionView[] {
  return [...sessions].sort((a, b) => {
    const timeDiff = (sessionSortAtMs(b) ?? 0) - (sessionSortAtMs(a) ?? 0);
    if (timeDiff !== 0) return timeDiff;
    const gseqDiff = compareSeq(b.lastEventGseq, a.lastEventGseq);
    if (gseqDiff !== 0) return gseqDiff;
    return b.session_id.localeCompare(a.session_id);
  });
}

export function partitionSessions(sessions: Record<string, SessionView>): {
  active: SessionView[];
  archived: SessionView[];
} {
  const all = Object.values(sessions);
  return {
    active: sortSessions(all.filter((s) => !s.archived)),
    archived: sortSessions(all.filter((s) => Boolean(s.archived))),
  };
}

export function workspaceOptionLabel(ws: { workspace_id: string; path_display: string; exists?: boolean }): string {
  if (ws.workspace_id === "default") return t("default (the default directory)");
  return ws.exists === false ? t("{path} (does not exist)", { path: ws.path_display }) : ws.path_display;
}

export function shortWorkspaceLabel(pathOrId: string): string {
  const trimmed = pathOrId.trim().replace(/[\\/]+$/, "");
  if (!trimmed || trimmed === "default") return "default";
  const parts = trimmed.split(/[\\/]/).filter(Boolean);
  return parts.at(-1) ?? trimmed;
}

export function buildCreateSessionParams(opts: {
  mode: "existing" | "custom";
  selectedWorkspaceId: string;
  customWorkspacePath: string;
  title: string;
  defaultTitle: string;
  baselineTier: Tier;
  ultra?: boolean;
}): { ok: true; params: NewSession } | { ok: false; error: string } {
  const title = opts.title.trim() || opts.defaultTitle;
  const route = opts.ultra ? { ultra: true } : { baseline_tier: opts.baselineTier };
  if (opts.mode === "custom") {
    const custom = opts.customWorkspacePath.trim();
    if (!custom) {
      return { ok: false, error: t("Enter the path of the working directory") };
    }
    return {
      ok: true,
      params: {
        workspace_id: custom,
        workspace_path: custom,
        title,
        ...route,
        policy_id: "default",
      },
    };
  }
  const wsId = opts.selectedWorkspaceId.trim() || "default";
  return {
    ok: true,
    params: {
      workspace_id: wsId,
      title,
      ...route,
      policy_id: "default",
    },
  };
}

export function createDefaultQuotaBuckets(): Record<string, QuotaBucketStatus> {
  return {
    "agy:gemini": {
      quota_bucket_id: "agy:gemini",
      provider_id: "agy",
      label: "agy:gemini",
      windows: [],
    },
    "claude:weekly": {
      quota_bucket_id: "claude:weekly",
      provider_id: "claude-bridge",
      label: "Claude",
      windows: [],
    },
  };
}

export function createInitialState(): AppState {
  return {
    connection: {
      status: "disconnected",
      serverInstanceId: null,
      logEpoch: null,
      device: null,
      advertisedMethods: [],
      unsupportedMethods: {},
      lastError: null,
    },
    sessions: {},
    workspaces: [{ workspace_id: "default", path_display: "default" }],
    activeSessionId: null,
    quotaBuckets: createDefaultQuotaBuckets(),
    cacheTtlRemainingMs: null,
    cacheTtlObservedAtMs: null,
    tiers: [],
    availableModels: [],
    features: { ...PRESET_FEATURES.ultra_saver },
    activePreset: "ultra_saver",
    notices: [],
  };
}
