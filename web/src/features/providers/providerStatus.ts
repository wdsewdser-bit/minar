import { t } from "../../i18n/translate.ts";
import { rawError } from "../../lib/errors.ts";
import type { ProviderModelCapability, ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../../types.ts";

export function providerAvailability(p: ProviderStatus | undefined): "ready" | "checking" | "unknown" | "unavailable" {
  if (!p) return "unknown";
  if (p.available) return "ready";
  if (p.conversation_status === "unknown") return "unknown";
  // Old backends use a null timestamp for a still-running check.
  return p.conversation_status === "checking" || p.checked_at_ms === null ? "checking" : "unavailable";
}

export const unavailableProviderLabel = (p: ProviderStatus): string => {
  const availability = providerAvailability(p);
  return availability === "checking"
    ? t("checking")
    : availability === "unknown"
      ? t("Not confirmed")
      : t("not available");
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
    (p?.models_supplemental?.includes(id) ? t(" · not in the list, added because it is known to work") : "")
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
  if (!p?.available) return t("The provider is not available");
  if (p.kind === "agy") return t("AGY cannot change the effort without changing the model");
  if (p.kind === "claude" || p.kind === "claude-bridge")
    return p.thinking_capabilities?.[model]?.supports_effort === true
      ? null
      : t("The SDK did not confirm that this model has an effort setting. Check again");
  return thinkingChoices(p, model, pool).length > 1 ? null : t("This model has no effort setting");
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

// Persistent is explicitly selected, never an automatic effort. Keep the native
// account capability separate from the backend's Responses adapter capability.
export function sessionThinkingChoices(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): ThinkingLevel[] {
  const ordinary = thinkingChoices(p, model, pool);
  if (!p?.available || model !== "gpt-6.3-astra") return ordinary;
  const cap = p.thinking_capabilities?.[model];
  const native = p.provider_id === "chatgpt" && p.kind === "chatgpt" && cap?.native_persistent === true;
  const responses = p.provider_id !== "chatgpt" && p.kind === "responses" && cap?.responses_persistent === true;
  return native || responses ? [...ordinary, "persistent"] : ordinary;
}

// Old servers support native Persistent sessions but cannot save it in tier bindings.
export function tierThinkingChoices(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): ThinkingLevel[] {
  const cap = p?.thinking_capabilities?.[model];
  return cap?.native_persistent_tier === true || cap?.responses_persistent === true
    ? sessionThinkingChoices(p, model, pool)
    : thinkingChoices(p, model, pool);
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

export function normalizeTarget(
  t: TierBindingTarget,
  p?: ProviderStatus,
  pool?: ModelPoolItem[],
  allowPersistentTier = false,
): TierBindingTarget {
  const display = displayTarget(t, p);
  const model = display.model_id;
  const cap = resolvedCapability(p, model);
  const levels = allowPersistentTier ? tierThinkingChoices(p, model, pool) : thinkingChoices(p, model, pool);
  const defaultLevel = findPoolItem(pool, p?.provider_id, model)?.default_thinking ?? cap?.default_thinking;
  const level = display.default_thinking;
  const highest =
    level === "max" ? [...ALL_LEVELS].reverse().find((candidate) => levels.includes(candidate)) : undefined;
  const fallback = highest ?? (defaultLevel && levels.includes(defaultLevel) ? defaultLevel : (levels[0] ?? "off"));
  return { ...t, model_id: model, default_thinking: levels.includes(level) ? level : fallback };
}

/** Reuse a remembered level when the target offers it. */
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

/** Why a provider could not be deleted, and what to do about it. */
export function providerDeleteError(err: unknown): string {
  const raw = rawError(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/PROVIDER_BUSY/.test(code + raw)) return t("A turn is running or waiting. Delete it after that");
  if (/BUILTIN_CHATGPT/.test(code + raw))
    return t("ChatGPT is built in and cannot be deleted. Its accounts are managed above");
  if (/KEY_DELETE_FAILED/.test(code + raw))
    return t("The saved key could not be removed, so the provider was not deleted");
  if (/FORBIDDEN/.test(raw)) return t("This device does not have the right to manage");
  return t("Not deleted: {error}", { error: raw.split(/\r?\n/)[0] });
}
