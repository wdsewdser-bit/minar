import type { CacheKeepaliveConfig } from "../../rpc/wire.ts";
import {
  formatDurationLabel,
  parseDurationInput,
  parseKeepaliveCountInput,
  thresholdSecs,
} from "../usage/cacheKeepalive.ts";

/** Cache lifetime, time between two probes and number of probes. */
export type KeepaliveField = "ttl" | "interval" | "count";

/** A provider, or one of its models. */
export interface KeepaliveTarget {
  provider: string;
  model?: string;
  /** The cache lifetime in seconds while nobody set one. */
  defaultTtl: number;
}

const PROVIDER_MAPS = {
  ttl: "providers",
  interval: "provider_keepalive_intervals",
  count: "provider_max_idle_keepalives",
} as const;
const MODEL_MAPS = {
  ttl: "models",
  interval: "model_keepalive_intervals",
  count: "model_max_idle_keepalives",
} as const;

/** The value that was set for exactly this target. */
export function overrideOf(
  config: CacheKeepaliveConfig,
  field: KeepaliveField,
  { provider, model }: KeepaliveTarget,
): number | undefined {
  return model === undefined
    ? config[PROVIDER_MAPS[field]]?.[provider]
    : config[MODEL_MAPS[field]]?.[provider]?.[model];
}

/** A model without a value of its own follows its provider. */
const fromProvider = (config: CacheKeepaliveConfig, field: KeepaliveField, { provider, model }: KeepaliveTarget) =>
  model === undefined ? undefined : config[PROVIDER_MAPS[field]]?.[provider];

const lifetime = (config: CacheKeepaliveConfig, target: KeepaliveTarget) =>
  overrideOf(config, "ttl", target) ?? fromProvider(config, "ttl", target) ?? target.defaultTtl;

/** What an empty field stands for. */
export function overridePlaceholder(
  config: CacheKeepaliveConfig,
  field: KeepaliveField,
  target: KeepaliveTarget,
): string {
  const parent = fromProvider(config, field, target);
  const ofModel = target.model !== undefined;
  if (field === "ttl") return `${ofModel ? "继承" : "缓存"} ${formatDurationLabel(parent ?? target.defaultTtl)}`;
  if (field === "count") return `${ofModel ? "继承" : "次数"} ${parent ?? config.max_idle_keepalives}`;
  const ttl = lifetime(config, target);
  const interval = parent ?? config.keepalive_interval_secs;
  // The server ignores an inherited interval that does not fit into the lifetime.
  return interval != null && interval >= 30 && interval < ttl
    ? `继承 ${formatDurationLabel(interval)}`
    : `自动 ${formatDurationLabel(thresholdSecs(ttl))}`;
}

const parse = (field: KeepaliveField, text: string) => {
  if (field === "count") return parseKeepaliveCountInput(text);
  return field === "ttl"
    ? parseDurationInput(text, { allowZero: true, min: 31, max: 604_800 })
    : parseDurationInput(text, { min: 30, max: 604_799 });
};

function withValue<T>(map: Record<string, T> | undefined, key: string, value: T | null): Record<string, T> {
  const next = { ...map };
  if (value === null) delete next[key];
  else next[key] = value;
  return next;
}

/** The settings after the text of one field was read; the same object when nothing changed. */
export function editOverride(
  config: CacheKeepaliveConfig,
  field: KeepaliveField,
  target: KeepaliveTarget,
  text: string,
): { ok: true; config: CacheKeepaliveConfig } | { ok: false; error: string } {
  const parsed = parse(field, text);
  if (!parsed.ok) return parsed;
  const { value } = parsed;
  if (value === (overrideOf(config, field, target) ?? null)) return { ok: true, config };
  const ttl = lifetime(config, target);
  if (field === "interval" && value !== null && ttl > 0 && value >= ttl)
    return { ok: false, error: `保活间隔必须小于对应缓存时间（${formatDurationLabel(ttl)}）` };
  const { provider, model } = target;
  if (model === undefined) {
    const map = PROVIDER_MAPS[field];
    return { ok: true, config: { ...config, [map]: withValue(config[map], provider, value) } };
  }
  const map = MODEL_MAPS[field];
  const models = withValue(config[map]?.[provider], model, value);
  return {
    ok: true,
    config: { ...config, [map]: withValue(config[map], provider, Object.keys(models).length ? models : null) },
  };
}
