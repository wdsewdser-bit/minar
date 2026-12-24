import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel } from "../../types.ts";
import { modelChoices, modelLabel } from "../providers/providerStatus.ts";

export const THINKING_LABELS: Record<ThinkingLevel, string> = {
  off: "关闭",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最高",
  persistent: "∞ 持久",
};

export const thinkingLabel = (level: string | undefined) =>
  level && level in THINKING_LABELS ? THINKING_LABELS[level as ThinkingLevel] : (level ?? "");

export const SEP = "\u0001";

export const optionKey = (provider: string, model: string) => provider + SEP + model;

/** The usable models of a provider: its enabled pool, else the discovered ones. */
export function providerModels(p: ProviderStatus | undefined, pool?: ModelPoolItem[]): string[] {
  if (!p) return [];
  if (pool)
    return [
      ...new Set(pool.filter((m) => m.provider_id === p.provider_id && m.enabled !== false).map((m) => m.model_id)),
    ];
  return modelChoices(p);
}

/** Short name of a model: its display name in the capability table, for Claude without the id in brackets. */
export const shortModelLabel = (id: string, pool?: ModelPoolItem[], providerId?: string, p?: ProviderStatus) =>
  modelLabel(id, pool, providerId, p).replace(/\s\(.*\)$/, "");
