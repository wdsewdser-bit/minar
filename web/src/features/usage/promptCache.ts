import { t } from "../../i18n/translate.ts";
import { formatCountdown } from "../../lib/format/time.ts";
import type { CacheHealthStatus, CacheKeepaliveStatus } from "../../types.ts";

/** The time until the prompt cache expires. */
export function cacheCountdown(ms: number | null): string {
  if (ms === null) return t("Not available: the cache has not been used yet");
  return ms <= 0 ? t("Cache expired") : formatCountdown(ms);
}

export interface PromptCacheState {
  status: CacheHealthStatus;
  remainingMs: number | null;
  /** The full text, for the context tab and the details of the quota. */
  detailLabel: string;
  /** The short text, for the pill in the sidebar. */
  shortLabel: string;
  tone: "ok" | "warn" | "muted";
}

export interface ResolvePromptCacheInput {
  turnRunning: boolean;
  /** cache_ttl_remaining_ms of usage.get, at observedAtMs. */
  serverRemainingMs: number | null;
  serverCacheStatus?: string | null;
  serverLastActivityMs?: number | null;
  serverTtlMs?: number | null;
  serverExpiresAtMs?: number | null;
  cacheKeepalive?: CacheKeepaliveStatus | null;
  observedAtMs?: number | null;
  events?: readonly { type: string; run_id?: string | null; at_ms?: number }[];
  activeRunId?: string | null;
  contextUsageObservedAtMs?: number | null;
  activeStreamLastDeltaAtMs?: number | null;
  fallbackTtlSecs?: number | null;
  nowMs: number;
}

const DEFAULT_TTL_SECS = 300;

const finite = (value: unknown) => (typeof value === "number" && Number.isFinite(value) ? value : null);
const positive = (value: unknown) => {
  const number = finite(value);
  return number !== null && number > 0 ? number : null;
};

/** What a running turn does while its request, and with it the cache, is alive. */
const TURN_ACTIVITY: ReadonlySet<string> = new Set(["message.part", "message.finalized", "tool.state", "run.started"]);

/** When the cache was used last: the newest of what the server says, the events and the text that arrives. */
function lastActivityMs(input: ResolvePromptCacheInput, turnRunning: boolean): number | null {
  let latest = Math.max(
    positive(input.serverLastActivityMs ?? input.cacheKeepalive?.last_activity_ms) ?? 0,
    positive(input.contextUsageObservedAtMs) ?? 0,
    turnRunning ? (positive(input.activeStreamLastDeltaAtMs) ?? 0) : 0,
  );
  const events = input.events ?? [];
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    const at = positive(event.at_ms);
    if (at === null) continue;
    if (at < latest) break;
    const ofTurn = !input.activeRunId || event.run_id === input.activeRunId;
    const request = event.type === "context.usage" || event.type === "usage.recorded";
    if (request ? ofTurn || !turnRunning : turnRunning && ofTurn && TURN_ACTIVITY.has(event.type)) latest = at;
  }
  return latest || null;
}

/** How long an entry lives: what the server says, then the default of the model, then five minutes. */
function ttlMs({ serverTtlMs, cacheKeepalive, fallbackTtlSecs }: ResolvePromptCacheInput): number {
  const server = positive(serverTtlMs) ?? positive(cacheKeepalive?.ttl_ms);
  const secs = positive(cacheKeepalive?.ttl_secs) ?? (server === null ? fallbackTtlSecs : Math.round(server / 1000));
  return (positive(secs) ?? DEFAULT_TTL_SECS) * 1000;
}

/** What the sidebar, the details of the quota and the context tab say about the prompt cache. */
export function resolvePromptCacheState(input: ResolvePromptCacheInput): PromptCacheState {
  const { cacheKeepalive: keepalive, nowMs } = input;
  const says = (status: CacheHealthStatus) => input.serverCacheStatus === status || keepalive?.cache_status === status;
  const turnRunning =
    input.turnRunning ||
    keepalive?.turn_running === true ||
    keepalive?.reason === "turn_running" ||
    says("active_turn");
  const noTtl = [input.serverTtlMs, keepalive?.ttl_ms, keepalive?.ttl_secs].some(
    (ttl) => typeof ttl === "number" && ttl <= 0,
  );

  const activity = noTtl ? null : lastActivityMs(input, turnRunning);
  const observed = positive(input.observedAtMs) ?? nowMs;
  const expiresAt = [
    finite(input.serverExpiresAtMs),
    finite(keepalive?.expires_at_ms),
    activity === null ? null : activity + ttlMs(input),
    ...[input.serverRemainingMs, keepalive?.remaining_ms].map((left) =>
      finite(left) === null ? null : Math.min(observed, nowMs) + left!,
    ),
  ].filter((at) => at !== null);
  const known = !noTtl && !says("unknown");
  const left = expiresAt.length ? Math.max(0, Math.max(...expiresAt) - nowMs) : null;
  // Without a TTL, or while the server does not know the cache, nothing left does not mean "expired".
  const remainingMs = left === 0 && !known ? null : left;

  // The cache is in use while a turn runs, whatever an older answer says about its end.
  if (turnRunning)
    return remainingMs
      ? {
          status: "active_turn",
          remainingMs,
          detailLabel: t("{time} · kept warm by the turn", { time: cacheCountdown(remainingMs) }),
          shortLabel: cacheCountdown(remainingMs),
          tone: "ok",
        }
      : {
          status: "active_turn",
          remainingMs: null,
          detailLabel: t("Kept warm by the turn"),
          shortLabel: t("in use"),
          tone: "ok",
        };
  if (remainingMs) {
    const label = cacheCountdown(remainingMs);
    return { status: "warm", remainingMs, detailLabel: label, shortLabel: label, tone: "ok" };
  }
  if (known && (remainingMs === 0 || says("expired")))
    return {
      status: "expired",
      remainingMs: 0,
      detailLabel: cacheCountdown(0),
      shortLabel: t("expired"),
      tone: "warn",
    };
  const detailLabel = noTtl ? t("Not available: the cache has no TTL") : cacheCountdown(null);
  return { status: "unknown", remainingMs: null, detailLabel, shortLabel: "—", tone: "muted" };
}
