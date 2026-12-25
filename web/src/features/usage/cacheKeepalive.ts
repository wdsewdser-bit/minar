import { locale, t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { CacheKeepaliveConfig } from "../../rpc/wire.ts";
import type { CacheKeepaliveStatus, DurableEvent } from "../../types.ts";

// Only replay changes relative to the loaded form. Unedited provider/model keys
// may have changed in another settings client since the draft was opened.
type Overrides = Record<string, number>;

function applyOverrides(latest: Overrides = {}, before: Overrides = {}, draft: Overrides = {}) {
  const next = { ...latest };
  for (const key of Object.keys(before)) if (!(key in draft)) delete next[key];
  for (const [key, value] of Object.entries(draft)) if (before[key] !== value) next[key] = value;
  return next;
}

export function mergeKeepalive(
  latest: CacheKeepaliveConfig,
  before: CacheKeepaliveConfig,
  draft: CacheKeepaliveConfig,
  json?: string,
) {
  const next = { ...latest };
  if (before.enabled !== draft.enabled) next.enabled = draft.enabled;
  for (const key of ["max_idle_keepalives", "subagent_max_idle_keepalives"] as const) {
    if (draft[key] !== before[key]) next[key] = draft[key];
  }
  if (json === undefined) return next;
  const overrides: Partial<CacheKeepaliveConfig> = JSON.parse(json);
  if (!overrides || typeof overrides !== "object" || Array.isArray(overrides))
    throw new Error(t("The setting must be a JSON object"));
  for (const key of ["providers", "provider_keepalive_intervals", "provider_max_idle_keepalives"] as const) {
    next[key] = applyOverrides(latest[key], before[key], overrides[key]);
  }
  for (const key of ["models", "model_keepalive_intervals", "model_max_idle_keepalives"] as const) {
    const models = { ...latest[key] };
    for (const provider of Object.keys({ ...before[key], ...overrides[key] })) {
      const values = applyOverrides(models[provider], before[key]?.[provider], overrides[key]?.[provider]);
      if (Object.keys(values).length) models[provider] = values;
      else delete models[provider];
    }
    next[key] = models;
  }
  return next;
}

/** Auto keepalive threshold matching backend threshold_secs. */
export function thresholdSecs(ttl: number): number {
  if (ttl <= 0) return 0;
  const margin = Math.max(30, Math.min(480, 55 + Math.trunc(((ttl - 300) * 425) / 3300)));
  return Math.max(1, ttl - margin);
}

export function formatDurationLabel(secs: number): string {
  if (secs === 0) return t("Off");
  if (secs % 3600 === 0) return `${secs / 3600}h`;
  if (secs % 60 === 0) return `${secs / 60}m`;
  return `${secs}s`;
}

export function formatDurationInput(secs: number | null | undefined): string {
  if (secs == null) return "";
  if (secs === 0) return "0";
  if (secs % 3600 === 0) return `${secs / 3600}h`;
  if (secs % 60 === 0) return `${secs / 60}m`;
  return String(secs);
}

/** Reads a duration (5m, 1h or seconds); empty is null. */
export function parseDurationInput(
  raw: string,
  opts: { allowZero?: boolean; min: number; max: number },
): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  const m = /^(\d+)\s*([smhSMH])?$/.exec(s);
  if (!m) return { ok: false, error: t("Enter seconds, or a number with m or h (such as 300, 5m or 1h)") };
  const num = Number(m[1]);
  const unit = (m[2] ?? "s").toLowerCase();
  const secs = unit === "h" ? num * 3600 : unit === "m" ? num * 60 : num;
  if (!Number.isSafeInteger(secs)) return { ok: false, error: t("The number is too large") };
  if (secs === 0 && opts.allowZero) return { ok: true, value: 0 };
  if (secs < opts.min || secs > opts.max) {
    return {
      ok: false,
      error: opts.allowZero
        ? t("It must be 0 (off) or {min} to {max} seconds", { min: opts.min, max: opts.max })
        : t("It must be {min} to {max} seconds", { min: opts.min, max: opts.max }),
    };
  }
  return { ok: true, value: secs };
}

export function parseKeepaliveCountInput(
  raw: string,
): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  if (!/^\d+$/.test(s)) return { ok: false, error: t("Enter a whole number from 0 to 10000") };
  const n = Number(s);
  if (!Number.isSafeInteger(n) || n < 0 || n > 10000)
    return { ok: false, error: t("The number must be from 0 to 10000") };
  return { ok: true, value: n };
}

/** Latest main-session probe from the ordered event stream. Legacy hit only
 * meant "some cached tokens", so it cannot justify a label for old records. */
export function latestCacheKeepaliveText(events: readonly Pick<DurableEvent, "type" | "data">[]): string | null {
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    if (event.type !== "cache.keepalive" || event.data.child_session_id != null) continue;
    const { cache_outcome, status, usage } = event.data;
    if (cache_outcome === undefined) return null;
    if (status === "failed")
      return t("The last request to keep the cache warm failed. The state of the cache is unknown.");
    if (status !== "succeeded") return null;
    const fields = usage && typeof usage === "object" ? (usage as Record<string, unknown>) : {};
    const tokens = (key: string) => {
      const value = fields[key];
      return typeof value === "number" && Number.isSafeInteger(value) && value > 0
        ? value.toLocaleString(locale)
        : null;
    };
    const read = tokens("cache_read_tokens");
    const write = fields.cache_write_known === true ? tokens("cache_write_tokens") : null;
    switch (cache_outcome) {
      case "warm_read":
        return read
          ? t("Last request to keep the cache warm: {tokens} tokens read from the cache", { tokens: read })
          : t("Last request to keep the cache warm: result unknown");
      case "partial_read":
        return read && write
          ? t("Last request to keep the cache warm: {read} tokens read from the cache, {write} written", {
              read,
              write,
            })
          : t("Last request to keep the cache warm: result unknown");
      case "cold_write":
        return write && fields.cache_read_tokens === 0
          ? t("Last request to keep the cache warm: nothing read, {tokens} tokens written", { tokens: write })
          : t("Last request to keep the cache warm: result unknown");
      case "unknown":
        return t("Last request to keep the cache warm: no result that can be checked");
      default:
        return null;
    }
  }
  return null;
}

const reasons: Record<string, string> = {
  disabled: t("switched off"),
  awaiting_baseline: t("waiting for a real request to start from"),
  turn_running: t("a turn is running"),
  prefix_too_small: t("the part that is cached is too small"),
  idle_limit: t("the limit of requests is reached"),
  failure_limit: t("several requests in a row failed or missed the cache"),
  quota_limit: t("the quota reached the limit for stopping"),
  ttl_expired: t("the cache expired"),
  backend_changed: t("the second provider changed, waiting for a real request"),
  configuration_changed: t("the settings changed, waiting for a real request"),
  ttl_configuration_changed: t("the TTL changed, waiting for a real request"),
  context_changed: t("the context changed"),
  model_or_effort_changed: t("the model or the effort changed"),
};

const ttlSources: Record<string, string> = {
  model: t("set for the model"),
  provider: t("set for the provider"),
  default: t("the default"),
};

export function cacheKeepaliveText(
  s: CacheKeepaliveStatus | null | undefined,
  ctx: { turnRunning?: boolean } = {},
): string {
  const ttlNote = s?.ttl_secs ? " · TTL " + s.ttl_secs + "s" : "";
  // During a run real requests refresh the cache.
  if (ctx.turnRunning || s?.reason === "turn_running")
    return t("A turn is running, its requests keep the cache warm{ttl}", { ttl: ttlNote });
  if (!s) return t("Keep warm: state not known yet");
  if (s.reason === "awaiting_baseline")
    return t(
      "Keeping warm has not started: no real request has finished since the server started. It begins after the next one{ttl}",
      { ttl: ttlNote },
    );
  const count = t("Requests to keep the cache warm: {count} of {max}", {
    count: s.count ?? 0,
    max: s.max_idle_keepalives ?? 1,
  });
  const metrics = s.cache_metrics_note ? " · " + s.cache_metrics_note : "";
  const source = s.ttl_source ?? "default";
  const ttl = s.ttl_secs
    ? t(" · TTL {secs}s ({source}){metrics}", {
        secs: s.ttl_secs,
        source: ttlSources[source] ?? source,
        metrics,
      })
    : metrics;
  if (s.reason) return t("{count} · stopped: {reason}{ttl}", { count, reason: reasons[s.reason] ?? s.reason, ttl });
  return t("{count}{note} · active, next one: {time}{ttl}", {
    count,
    note: s.background_active ? t(" (no limit while a background job runs)") : "",
    time: s.next_at_ms ? formatTime(s.next_at_ms) : t("not planned yet"),
    ttl,
  });
}
