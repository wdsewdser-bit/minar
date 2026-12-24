import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { RunReceipt, TokenField } from "../../rpc/wire.ts";

export const RUN_RECEIPT_METHOD = "usage.receipt";

export const RECEIPT_TOKEN_FIELDS: ReadonlyArray<readonly [TokenField, string]> = [
  ["input_uncached", "未缓存输入"],
  ["cache_read", "缓存读取"],
  ["cache_write", "缓存写入"],
  ["cache_write_5m", "其中 5 分钟写入"],
  ["cache_write_1h", "其中 1 小时写入"],
  ["cache_write_30m", "其中 30 分钟写入"],
  ["cache_write_12h", "其中 12 小时写入"],
  ["output", "输出"],
  ["reasoning", "其中思考输出"],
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
    throw new Error("用量明细的版本或所属回合不匹配");
  return receipt;
}

export const receiptTokens = (value: number | null | undefined): string =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 ? value.toLocaleString("zh-CN") : "未知";

export function receiptBillingProfile(profile: string | null | undefined): string {
  switch (profile) {
    case "openai_api":
      return "OpenAI API";
    case "anthropic_api":
      return "Anthropic API";
    case "claude_subscription":
      return "Claude 订阅";
    case "chatgpt_subscription":
      return "ChatGPT 订阅";
    default:
      return "计费口径未知";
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
