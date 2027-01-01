import { locale, t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { LifetimeUsage, LifetimeUsageBucket, LifetimeUsageCounter } from "../../types.ts";

const number = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value) && value >= 0;
const integer = (value: unknown): value is number => number(value) && Number.isSafeInteger(value);
const record = (value: unknown): value is Record<string, unknown> =>
  !!value && typeof value === "object" && !Array.isArray(value);
const fields = ["total_tokens", "input_uncached", "cache_read", "cache_write", "output", "reasoning"] as const;
function bucket(value: unknown): value is LifetimeUsageBucket {
  if (!record(value) || !record(value.coverage) || !record(value.totals) || !record(value.cost)) return false;
  const coverage = value.coverage;
  const totals = value.totals;
  const cost = value.cost;
  if (!["total", "complete", "partial", "unknown"].every((k) => integer(coverage[k]))) return false;
  return (
    fields.every((key) => {
      const field = totals[key];
      return record(field) && (field.tokens === null || integer(field.tokens)) && integer(field.reported_attempts);
    }) &&
    (cost.usd === null || number(cost.usd)) &&
    integer(cost.reported_attempts)
  );
}

export function parseLifetimeUsage(value: unknown, sessionId: string): LifetimeUsage | null {
  if (
    !record(value) ||
    value.version !== 1 ||
    value.session_id !== sessionId ||
    value.scope !== "session_and_descendants" ||
    value.cost_basis !== "stored_or_local_api_equivalent_not_invoice" ||
    !bucket(value)
  )
    return null;
  if (!Array.isArray(value.by_model) || !value.by_model.every(bucket)) return null;
  return value as unknown as LifetimeUsage;
}

export function lifetimeCounterText(
  counter: LifetimeUsageCounter | undefined,
  total: number,
  hasPartial = false,
): string {
  if (counter?.tokens == null) return t("Unknown");
  return (hasPartial || counter.reported_attempts < total ? "≥" : "") + counter.tokens.toLocaleString(locale);
}

export function lifetimeCostText(bucket: LifetimeUsageBucket): string {
  if (bucket.cost.usd == null) return t("Unknown");
  const lower = bucket.coverage.partial > 0 || bucket.cost.reported_attempts < bucket.coverage.total ? "≥" : "";
  return lower + "$" + bucket.cost.usd.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 });
}

export function lifetimeShortLabel(u: LifetimeUsage): string {
  const counter = u.totals.total_tokens;
  const tokens =
    counter.tokens == null
      ? t("Unknown")
      : (u.coverage.partial > 0 || counter.reported_attempts < u.coverage.total ? "≥" : "") +
        formatTokens(counter.tokens);
  const cost = u.cost.usd == null ? "" : " · " + lifetimeCostText(u);
  return t("Session total {tokens}{cost}", { tokens, cost });
}
