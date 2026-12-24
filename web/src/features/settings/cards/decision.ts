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
  if (!ao?.active) return null;
  return ao.reason || `近 ${ao.samples} 轮预取净收益为负（净收益 ${ao.net}），已自动将决策 API 分流降级为关闭`;
}
type ReadOnlyKey = "configured" | "reason" | "keys" | "saved_keys" | "environment_keys" | "prefetch_auto_off";
type EditableKey = Exclude<keyof DecisionSettings, ReadOnlyKey>;

/** The settings that this page changes: the name in the list of unsaved changes, and the value where the server sent none. */
const EDITABLE: { [K in EditableKey]-?: [label: string, missing?: DecisionSettings[K]] } = {
  auto_tier: ["自动决策", false],
  auto_tier_mode: ["自动模式", "effort"],
  auto_tier_shadow: ["影子模式", false],
  tier_upgrade_threshold: ["升档置信门槛", 0.6],
  tier_downgrade_threshold: ["降档置信门槛", 0.85],
  tier_slump_protection_turns: ["防滑坡保护轮数", 3],
  tier_downgrade_confirmations: ["降档保守策略", 2],
  api_key_env: ["环境变量名"],
  prefetch_backend: ["预取分流后端"],
  prefetch_mode: ["预取方式"],
  prefetch_subagent_timeout_ms: ["子代理超时"],
  early_stop_threshold: ["续跑阈值", 0.9],
  early_stop_timeout_ms: ["回合末决策超时", 6000],
  early_stop: ["提前停止时自动续跑一次", false],
  prefetch_next: ["省钱预取第二阶段（开发）", false],
  prefetch_cost_gate: ["净成本门槛（开发）", true],
  prefetch_prices: ["自动化"],
  prefetch_auto_off_window: ["净收益自动关统计窗口", 50],
  prefetch_threshold: ["预取阈值"],
  relevance_threshold: ["文件相关性阈值"],
  max_files: ["自动化"],
  timeout_ms: ["自动化"],
  prefetch_locate: ["自动化"],
};
const EDITABLE_KEYS = Object.keys(EDITABLE) as EditableKey[];

type DecisionPatch = Required<Omit<Pick<DecisionSettings, EditableKey>, "prefetch_prices">> &
  Pick<DecisionSettings, "prefetch_prices">;

export function decisionPatch(settings: DecisionSettings): DecisionPatch {
  const values = EDITABLE_KEYS.map((key) => [key, settings[key] ?? EDITABLE[key][1]] as const);
  return Object.fromEntries(values.filter(([, value]) => value !== undefined)) as DecisionPatch;
}

/** The names of the settings that differ from the saved ones. */
export function changedDecisionLabels(draft: DecisionSettings, saved: DecisionSettings): string[] {
  const next = decisionPatch(draft);
  const now = decisionPatch(saved);
  const changed = EDITABLE_KEYS.filter((key) => JSON.stringify(next[key]) !== JSON.stringify(now[key]));
  return [...new Set(changed.map((key) => EDITABLE[key][0]))];
}
