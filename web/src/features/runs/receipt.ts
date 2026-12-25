import { locale, t } from "../../i18n/translate.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { RunReceipt, TokenField } from "../../rpc/wire.ts";

export const RUN_RECEIPT_METHOD = "usage.receipt";

export const RECEIPT_TOKEN_FIELDS: ReadonlyArray<readonly [TokenField, string]> = [
  ["input_uncached", t("Input, not cached")],
  ["cache_read", t("Read from the cache")],
  ["cache_write", t("Written to the cache")],
  ["cache_write_5m", t("of this for 5 minutes")],
  ["cache_write_1h", t("of this for 1 hour")],
  ["cache_write_30m", t("of this for 30 minutes")],
  ["cache_write_12h", t("of this for 12 hours")],
  ["output", t("Output")],
  ["reasoning", t("of this for thinking")],
];

export async function readRunReceipt(
  client: Pick<HarnessRpcClient, "call">,
  sessionId: string,
  runId: string,
): Promise<RunReceipt> {
  const receipt = await client.call("usage.receipt", { session_id: sessionId, run_id: runId });
  if (
    receipt?.version !== 1 ||
    receipt.session_id !== sessionId ||
    receipt.run_id !== runId ||
    receipt.scope !== "main_requests_only"
  )
    throw new Error(t("The usage details have another version or belong to another turn"));
  return receipt;
}

export const receiptTokens = (value: number | null | undefined): string =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 ? value.toLocaleString(locale) : t("Unknown");

export function receiptBillingProfile(profile: string | null | undefined): string {
  switch (profile) {
    case "openai_api":
      return "OpenAI API";
    case "anthropic_api":
      return "Anthropic API";
    case "claude_subscription":
      return t("Claude subscription");
    case "chatgpt_subscription":
      return t("ChatGPT subscription");
    default:
      return t("Billing unknown");
  }
}

export function runElapsedMs(receipt: Pick<RunReceipt, "started_at_ms" | "ended_at_ms">): number | null {
  const { started_at_ms: start, ended_at_ms: end } = receipt;
  return typeof start === "number" &&
    typeof end === "number" &&
    Number.isFinite(end) &&
    Number.isFinite(start) &&
    end >= start
    ? end - start
    : null;
}
