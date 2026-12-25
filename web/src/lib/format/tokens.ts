import { t } from "../../i18n/translate.ts";
/** 800, 12.3k, 126k, 1.2M: one decimal below 100k and 10M, none above. */
export function formatTokens(n: number): string {
  if (!Number.isFinite(n)) return "—";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1).replace(/\.0$/, "")}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1).replace(/\.0$/, "")}k`;
  return String(Math.round(n));
}

/** A limit as its field shows it: 128k, or every digit when it is no whole number of thousands. */
export function tokenInput(n: number | null | undefined): string {
  if (n == null) return "";
  return n >= 1000 && n % 1000 === 0 ? `${n / 1000}k` : String(n);
}

/** `null` is an empty field: the limit of the level above counts. */
export type TokenInput = { ok: true; value: number | null } | { ok: false; error: string };

/** Reads a limit field: digits, or a number with k for thousands. */
function parseTokenInput(
  raw: string,
  { min, max, example }: { min: number; max: number; example: string },
): TokenInput {
  const text = raw.trim();
  if (!text) return { ok: true, value: null };
  const match = /^([0-9]+(?:\.[0-9]+)?)\s*(k)?$/i.exec(text);
  if (!match)
    return {
      ok: false,
      error: t("Enter a whole number, or one with k for thousands (for example {example})", { example }),
    };
  const value = Number(match[1]) * (match[2] ? 1000 : 1);
  if (!Number.isInteger(value)) return { ok: false, error: t("The number of tokens must be a whole number") };
  if (value < min || value > max)
    return { ok: false, error: t("It must be between {min} and {max} tokens", { min, max }) };
  return { ok: true, value };
}

export const parseContextWindowInput = (raw: string) =>
  parseTokenInput(raw, { min: 1000, max: 10_000_000, example: "256k" });

/** The limit of one answer (max_tokens). */
export const parseOutputLimitInput = (raw: string) =>
  parseTokenInput(raw, { min: 256, max: 2_000_000, example: "128k" });
