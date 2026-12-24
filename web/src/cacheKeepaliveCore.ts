import type { DurableEvent } from "./types.ts";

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
    throw new Error("覆盖配置应为 JSON 对象");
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

/** 与后端一致的自动保活阈值计算 / Auto keepalive threshold matching backend threshold_secs. */
export function thresholdSecs(ttl: number): number {
  if (ttl <= 0) return 0;
  const margin = Math.max(30, Math.min(480, 55 + Math.trunc(((ttl - 300) * 425) / 3300)));
  return Math.max(1, ttl - margin);
}

export function formatDurationLabel(secs: number): string {
  if (secs === 0) return "关闭";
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

/** 解析时间输入（支持 5m / 1h / 纯秒数），留空返回 null / Parse duration input (5m, 1h, or seconds); empty returns null. */
export function parseDurationInput(
  raw: string,
  opts: { allowZero?: boolean; min: number; max: number },
): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  const m = /^(\d+)\s*([smhSMH])?$/.exec(s);
  if (!m) return { ok: false, error: "请输入秒数或带 m/h 后缀（如 5m、1h、300）" };
  const num = Number(m[1]);
  const unit = (m[2] ?? "s").toLowerCase();
  const secs = unit === "h" ? num * 3600 : unit === "m" ? num * 60 : num;
  if (!Number.isSafeInteger(secs)) return { ok: false, error: "数值超出安全整数范围" };
  if (secs === 0 && opts.allowZero) return { ok: true, value: 0 };
  if (secs < opts.min || secs > opts.max) {
    return {
      ok: false,
      error: opts.allowZero ? `需为 0（关闭）或 ${opts.min}~${opts.max} 秒` : `需在 ${opts.min}~${opts.max} 秒之间`,
    };
  }
  return { ok: true, value: secs };
}

export function parseKeepaliveCountInput(
  raw: string,
): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  if (!/^\d+$/.test(s)) return { ok: false, error: "保活次数需为非负整数（0~10000）" };
  const n = Number(s);
  if (!Number.isSafeInteger(n) || n < 0 || n > 10000) return { ok: false, error: "保活次数需在 0~10000 之间" };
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
    if (status === "failed") return "最近保活探测失败，缓存结果未知";
    if (status !== "succeeded") return null;
    const fields = usage && typeof usage === "object" ? (usage as Record<string, unknown>) : {};
    const tokens = (key: string) => {
      const value = fields[key];
      return typeof value === "number" && Number.isSafeInteger(value) && value > 0
        ? value.toLocaleString("zh-CN")
        : null;
    };
    const read = tokens("cache_read_tokens");
    const write = fields.cache_write_known === true ? tokens("cache_write_tokens") : null;
    switch (cache_outcome) {
      case "warm_read":
        return read ? `最近保活：读取了 ${read} 缓存 token` : "最近保活：缓存结果未知";
      case "partial_read":
        return read && write ? `最近保活：读取 ${read}，另写入 ${write} 缓存 token` : "最近保活：缓存结果未知";
      case "cold_write":
        return write && fields.cache_read_tokens === 0
          ? `最近保活：未读到缓存，写入 ${write} token`
          : "最近保活：缓存结果未知";
      case "unknown":
        return "最近保活：未取得可验证的缓存结果";
      default:
        return null;
    }
  }
  return null;
}

const reasons: Record<string, string> = {
  disabled: "已关闭",
  awaiting_baseline: "等待真实请求建立基线",
  turn_running: "回合运行中",
  prefix_too_small: "缓存前缀不足",
  idle_limit: "已达次数上限",
  failure_limit: "连续失败或未命中",
  quota_limit: "额度达到停止阈值",
  ttl_expired: "缓存已过期",
  backend_changed: "备用供应商已变化，等待真实请求命中",
  configuration_changed: "配置变化，等待真实请求命中",
  ttl_configuration_changed: "TTL 变化，等待真实请求",
  context_changed: "上下文已变更",
  model_or_effort_changed: "模型或思考强度已变更",
};
export function cacheKeepaliveText(
  s: CacheKeepaliveStatus | null | undefined,
  ctx: { turnRunning?: boolean } = {},
): string {
  const ttlNote = s?.ttl_secs ? " · TTL " + s.ttl_secs + "s" : "";
  // 回合进行中保活本来就不发请求，真实请求在续缓存 / During a run real requests refresh the cache.
  if (ctx.turnRunning || s?.reason === "turn_running") return "回合进行中，缓存由真实请求维持" + ttlNote;
  if (!s) return "保活：等待状态";
  if (s.reason === "awaiting_baseline")
    return "保活尚未开始：服务重启后还没有完成过真实请求，下一次请求结束后自动建立基线" + ttlNote;
  const count = "已尝试保活 " + (s.count ?? 0) + "/" + (s.max_idle_keepalives ?? 1) + " 次";
  const metrics = s.cache_metrics_note ? " · " + s.cache_metrics_note : "";
  const ttl = s.ttl_secs
    ? " · TTL " +
      s.ttl_secs +
      "s（" +
      ({ model: "模型覆盖", provider: "供应商设置", default: "默认值" }[s.ttl_source ?? "default"] ?? s.ttl_source) +
      "）" +
      metrics
    : metrics;
  if (s.reason) return count + " · 已停止：" + (reasons[s.reason] ?? s.reason) + ttl;
  return (
    count +
    (s.background_active ? "（后台任务期间不限次数）" : "") +
    " · 保活中，下次 " +
    (s.next_at_ms
      ? new Date(s.next_at_ms).toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit", second: "2-digit" })
      : "等待排程") +
    ttl
  );
}
