import { t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { TurnUsageSummary } from "../../types.ts";

export const CACHE_INVALIDATION_WRITE_THRESHOLD = 1024;

export function parseTurnUsage(data: Record<string, unknown> | undefined): TurnUsageSummary | null {
  if (!data?.usage || typeof data.usage !== "object" || Array.isArray(data.usage)) return null;
  const u = data.usage as Record<string, unknown>;
  if (
    typeof u.input_tokens !== "number" ||
    typeof u.output_tokens !== "number" ||
    typeof u.cache_read_tokens !== "number" ||
    typeof u.cache_hit_rate !== "number"
  ) {
    return null;
  }
  return {
    input_tokens: u.input_tokens,
    uncached_input_tokens: typeof u.uncached_input_tokens === "number" ? u.uncached_input_tokens : 0,
    output_tokens: u.output_tokens,
    cache_read_tokens: u.cache_read_tokens,
    cache_write_tokens: typeof u.cache_write_tokens === "number" ? u.cache_write_tokens : null,
    cache_hit_rate: u.cache_hit_rate,
  };
}

export interface TurnUsageView {
  text: string;
  cacheInvalidated: boolean;
  inputText: string;
  cacheText: string;
  outputText: string;
}

export function formatTurnUsage(usage: TurnUsageSummary): TurnUsageView {
  const inputText = t("Input {tokens}", { tokens: formatTokens(usage.input_tokens) });
  const hitPct = Math.round(Math.max(0, Math.min(1, usage.cache_hit_rate)) * 100);
  const writeTokens = typeof usage.cache_write_tokens === "number" ? usage.cache_write_tokens : null;
  const cacheText =
    writeTokens !== null
      ? t("Cache read {percent}% · write {tokens}", { percent: hitPct, tokens: formatTokens(writeTokens) })
      : t("Cache read {percent}%", { percent: hitPct });
  const outputText = t("Output {tokens}", { tokens: formatTokens(usage.output_tokens) });
  const cacheInvalidated = usage.cache_read_tokens === 0 && (writeTokens ?? 0) >= CACHE_INVALIDATION_WRITE_THRESHOLD;
  return {
    text: `${inputText} · ${cacheText} · ${outputText}`,
    cacheInvalidated,
    inputText,
    cacheText,
    outputText,
  };
}
