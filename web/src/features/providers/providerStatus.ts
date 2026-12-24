import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../../types.ts";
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
export function providerAvailability(p: ProviderStatus | undefined): "ready" | "checking" | "unknown" | "unavailable" {
  if (!p) return "unknown";
  if (p.available) return "ready";
  if (p.conversation_status === "unknown") return "unknown";
  // Old backends use a null timestamp for a still-running check.
  return p.conversation_status === "checking" || p.checked_at_ms === null ? "checking" : "unavailable";
}
export const unavailableProviderLabel = (p: ProviderStatus): string => {
  const availability = providerAvailability(p);
  return availability === "checking" ? "检测中" : availability === "unknown" ? "未确认" : "不可用";
};

const ALL_LEVELS: ThinkingLevel[] = ["off", "low", "medium", "high", "xhigh", "max"];
// Offer Max wherever the model exposes XHigh; the wire adapter falls back when needed.
function withMax(levels: ThinkingLevel[]): ThinkingLevel[] {
  return levels.includes("xhigh") && !levels.includes("max") ? [...levels, "max"] : levels;
}
export const family = (model: string) => model.replace(/-(off|low|medium|high|xhigh|max)$/, "");
function splitVariant(model: string): [string, ThinkingLevel] | null {
  const m = model.match(/^(.*)-(off|low|medium|high|xhigh|max)$/);
  return m?.[1] ? [m[1], m[2] as ThinkingLevel] : null;
}
function shouldFoldGroup(kind: string | undefined, variants: Set<ThinkingLevel>): boolean {
  if (variants.size === 0) return false;
  if (kind === "agy") return true;
  return variants.size >= 2 && (variants.has("medium") || variants.has("high"));
}
export function foldProviderModels(models: string[], kind?: string): string[] {
  const groups = new Map<string, Set<ThinkingLevel>>();
  for (const m of models) {
    const split = splitVariant(m);
    if (!split) continue;
    const set = groups.get(split[0]) ?? new Set<ThinkingLevel>();
    set.add(split[1]);
    groups.set(split[0], set);
  }
  const out: string[] = [];
  const seen = new Set<string>();
  for (const m of models) {
    const split = splitVariant(m);
    const id = split && shouldFoldGroup(kind, groups.get(split[0])!) ? split[0] : m;
    if (!seen.has(id)) {
      seen.add(id);
      out.push(id);
    }
  }
  return out;
}
export function findPoolItem(
  pool: ModelPoolItem[] | undefined,
  providerId: string | undefined,
  modelId: string,
): ModelPoolItem | undefined {
  if (!pool?.length || !modelId) return undefined;
  const base = family(modelId);
  return (
    pool.find((m) => (!providerId || m.provider_id === providerId) && m.model_id === modelId) ??
    pool.find((m) => (!providerId || m.provider_id === providerId) && m.model_id === base) ??
    (providerId ? undefined : pool.find((m) => m.model_id === modelId || m.model_id === base))
  );
}
export function modelChoices(p?: ProviderStatus, showSonnet = false): string[] {
  const models = p?.folded_models ?? foldProviderModels(p?.models ?? [], p?.kind);
  const version = (id: string) => id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)$/);
  return models
    .filter((m) => showSonnet || !p?.kind.startsWith("claude") || !/sonnet/i.test(m))
    .filter((id) => {
      const current = version(id);
      if (!current) return true;
      return !models.some((other) => {
        const next = version(other);
        return (
          next?.[1] === current[1] && (+next[2] > +current[2] || (+next[2] === +current[2] && +next[3] > +current[3]))
        );
      });
    });
}
export function modelOptionLabel(id: string, p?: ProviderStatus, pool?: ModelPoolItem[]): string {
  return (
    modelLabel(id, pool, p?.provider_id, p) +
    (p?.models_supplemental?.includes(id) ? " · 列表未收录，按已知可用加入" : "")
  );
}
function resolvedCapability(p: ProviderStatus | undefined, id: string): ProviderModelCapability | undefined {
  const map = p?.resolved_model_capabilities;
  return (
    map?.[id] ??
    Object.values(map ?? {}).find(
      (cap) => cap.model_aliases?.includes(id) || Object.values(cap.effort_variants ?? {}).includes(id),
    )
  );
}
export function modelLabel(id: string, pool?: ModelPoolItem[], providerId?: string, p?: ProviderStatus): string {
  const fromPool = findPoolItem(pool, providerId, id)?.display_name;
  if (fromPool) return fromPool;
  const fromProvider =
    resolvedCapability(p, id)?.display_name ??
    p?.thinking_capabilities?.[id]?.display_name ??
    p?.thinking_capabilities?.[family(id)]?.display_name;
  if (fromProvider) return fromProvider;
  const match = id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)(.*)$/);
  return match ? match[1][0].toUpperCase() + match[1].slice(1) + " " + match[2] + "." + match[3] + " (" + id + ")" : id;
}
export function modelMismatch(selected?: string, actual?: string): boolean {
  if (!selected || !actual) return false;
  if (selected === actual) return false;
  // Folded base models (e.g. gemini-4-neon) resolve to effort-suffixed wire IDs (gemini-4-neon-high).
  if (selected === family(actual)) return false;
  // Old replay may contain only a Claude short name, not its resolved model ID.
  const actualFamily = actual.match(/^claude-(fable|opus|haiku|sonnet)-[0-9]/);
  return selected !== actualFamily?.[1];
}
export function modelVisionSupport(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): boolean | undefined {
  const item = findPoolItem(pool, p?.provider_id, model);
  if (item) return item.supports_vision;
  const cap =
    resolvedCapability(p, model) ?? p?.thinking_capabilities?.[model] ?? p?.thinking_capabilities?.[family(model)];
  if (cap?.supports_vision !== undefined) return cap.supports_vision;
  return undefined;
}
export function autoThinkingReason(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): string | null {
  if (!p?.available) return "供应商不可用";
  if (p.kind === "agy") return "AGY 当前协议不能独立调强度而保持模型不变";
  if (p.kind === "claude" || p.kind === "claude-bridge")
    return p.thinking_capabilities?.[model]?.supports_effort === true
      ? null
      : "SDK 未确认当前模型支持 effort，请重新检测";
  return thinkingChoices(p, model, pool).length > 1 ? null : "当前模型不支持可调思考强度";
}
export function thinkingChoices(p: ProviderStatus | undefined, model: string, pool?: ModelPoolItem[]): ThinkingLevel[] {
  // DeepSeek advertises sparse wire levels, but also accepts medium and disabled.
  if ((/deepseek/i.test(model) || p?.kind === "deepseek") && model !== "deepseek-reasoner") {
    return ["off", "low", "medium", "high", "max"];
  }
  const poolLevels = findPoolItem(pool, p?.provider_id, model)?.supported_thinking_levels;
  if (poolLevels && poolLevels.length > 0) return withMax(poolLevels.filter((level) => level !== "persistent"));
  const base = family(model);
  const capLevels =
    resolvedCapability(p, model)?.effort_levels ??
    p?.thinking_capabilities?.[model]?.effort_levels ??
    p?.thinking_capabilities?.[base]?.effort_levels;
  if (capLevels && capLevels.length > 0) {
    return withMax(ALL_LEVELS.filter((level) => capLevels.includes(level)));
  }
  if (p?.resolved_model_capabilities) return ["off"];
  // Compatibility for older servers without resolved capability data.
  if (p?.kind === "agy") return withMax(ALL_LEVELS.filter((t) => p.models.includes(base + "-" + t)));
  if (p?.models?.length) {
    const folded = foldProviderModels(p.models, p.kind);
    if (folded.includes(base) && !p.models.includes(base)) {
      const variants = ALL_LEVELS.filter((t) => p.models.includes(base + "-" + t));
      if (variants.length > 0) return withMax(variants);
    }
  }
  if (model === "deepseek-reasoner") return ["high"];
  if (p?.kind.startsWith("claude") || p?.kind === "anthropic")
    return /opus|fable/.test(model) ? [...ALL_LEVELS] : ["off", "low", "medium", "high"];
  return /gpt-[56]|o[134]/.test(model) ? [...ALL_LEVELS] : ["off"];
}
// Native Persistent is a distinct session-only opt-in, never an automatic effort
// or a tier default. Neither a model name nor a third-party catalogue suffices.
export function sessionThinkingChoices(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): ThinkingLevel[] {
  const ordinary = thinkingChoices(p, model, pool);
  return p?.provider_id === "chatgpt" &&
    p.kind === "chatgpt" &&
    p.available &&
    model === "gpt-6.3-astra" &&
    p.thinking_capabilities?.[model]?.native_persistent === true
    ? [...ordinary, "persistent"]
    : ordinary;
}
// Project an old saved wire ID for display without mutating the saved selection.
export function displayTarget(t: TierBindingTarget, p?: ProviderStatus): TierBindingTarget {
  if (p?.resolved_model_capabilities) {
    if (p.resolved_model_capabilities[t.model_id]) return t;
    for (const [id, cap] of Object.entries(p.resolved_model_capabilities)) {
      const level = ALL_LEVELS.find((l) => cap.effort_variants?.[l] === t.model_id);
      if (level) return { ...t, model_id: id, default_thinking: p.kind === "agy" ? t.default_thinking : level };
    }
    return t;
  }
  const base = family(t.model_id);
  return p && modelChoices(p).includes(base) ? { ...t, model_id: base } : t;
}
export function normalizeTarget(t: TierBindingTarget, p?: ProviderStatus, pool?: ModelPoolItem[]): TierBindingTarget {
  const display = displayTarget(t, p);
  const model = display.model_id;
  const cap = resolvedCapability(p, model);
  const levels = thinkingChoices(p, model, pool);
  const defaultLevel = findPoolItem(pool, p?.provider_id, model)?.default_thinking ?? cap?.default_thinking;
  const level = display.default_thinking;
  const highest =
    level === "max" ? [...ALL_LEVELS].reverse().find((candidate) => levels.includes(candidate)) : undefined;
  const fallback = highest ?? (defaultLevel && levels.includes(defaultLevel) ? defaultLevel : (levels[0] ?? "off"));
  return { ...t, model_id: model, default_thinking: levels.includes(level) ? level : fallback };
}
/** 记住的档位在目标模型上可用就沿用，否则保持归一化结果 / Reuse a remembered level when the target offers it. */
export function restoreThinking(
  t: TierBindingTarget,
  remembered: string | undefined,
  p?: ProviderStatus,
  pool?: ModelPoolItem[],
): TierBindingTarget {
  if (!remembered || remembered === t.default_thinking) return t;
  const candidate = normalizeTarget({ ...t, default_thinking: remembered as ThinkingLevel }, p, pool);
  return candidate.default_thinking === remembered ? candidate : t;
}
