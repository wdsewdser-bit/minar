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
  /** 可删除的稳定引用：保存态与环境变量态 / Stable deletable references (saved and environment keys). */
  saved_keys?: Array<{ key_id: string; source: "saved"; suffix: string }>;
  environment_keys?: Array<{ key_id: string; source: "environment"; name: string }>;
  configured: boolean;
  reason: string | null;
}
/** 决策后端预连接的前端节流窗口 / Client-side warm-up throttle window. */
export const DECISION_WARM_INTERVAL_MS = 30_000;

/** 输入框聚焦时预热决策后端：节流到每窗口一次，失败静默，绝不阻塞发送。
 *  Warm the decision backend on composer focus: once per window, silent on failure, never blocks sending. */
export function makeDecisionWarmer(
  warm: () => Promise<unknown>,
  intervalMs = DECISION_WARM_INTERVAL_MS,
  now: () => number = () => Date.now(),
): () => boolean {
  let last = Number.NEGATIVE_INFINITY;
  return () => {
    const at = now();
    if (at - last < intervalMs) return false;
    last = at;
    void warm().catch(() => {});
    return true;
  };
}

export function decisionNotice(settings: DecisionSettings): string | null {
  if (
    settings.prefetch_backend !== "gemini" &&
    !settings.early_stop &&
    !settings.auto_tier &&
    !settings.auto_tier_shadow
  )
    return null;
  return settings.reason ?? (settings.configured ? null : "未配置 key / 决策 API 未配置");
}
export function prefetchAutoOffNotice(settings: DecisionSettings): string | null {
  const ao = settings.prefetch_auto_off;
  if (!ao || !ao.active) return null;
  return ao.reason || `近 ${ao.samples} 轮预取净收益为负（净收益 ${ao.net}），已自动将决策 API 分流降级为关闭`;
}
export function decisionPatch(s: DecisionSettings) {
  return {
    auto_tier: s.auto_tier ?? false,
    auto_tier_mode: s.auto_tier_mode ?? "effort",
    auto_tier_shadow: s.auto_tier_shadow ?? false,
    tier_upgrade_threshold: s.tier_upgrade_threshold ?? 0.6,
    tier_downgrade_threshold: s.tier_downgrade_threshold ?? 0.85,
    tier_slump_protection_turns: s.tier_slump_protection_turns ?? 3,
    tier_downgrade_confirmations: s.tier_downgrade_confirmations ?? 2,
    api_key_env: s.api_key_env,
    prefetch_backend: s.prefetch_backend,
    prefetch_mode: s.prefetch_mode,
    prefetch_subagent_timeout_ms: s.prefetch_subagent_timeout_ms,
    early_stop_threshold: s.early_stop_threshold ?? 0.9,
    early_stop_timeout_ms: s.early_stop_timeout_ms ?? 6000,
    early_stop: s.early_stop ?? false,
    prefetch_next: s.prefetch_next ?? false,
    prefetch_cost_gate: s.prefetch_cost_gate ?? true,
    ...(s.prefetch_prices ? { prefetch_prices: s.prefetch_prices } : {}),
    prefetch_auto_off_window: s.prefetch_auto_off_window ?? 50,
    prefetch_threshold: s.prefetch_threshold,
    relevance_threshold: s.relevance_threshold,
    max_files: s.max_files,
    timeout_ms: s.timeout_ms,
    prefetch_locate: s.prefetch_locate,
  };
}
