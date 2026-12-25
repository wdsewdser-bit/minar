import { t } from "../../i18n/translate.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError } from "../../rpc/codec.ts";

export const INPUT_WITHDRAWN_LABEL = t("Withdrawn · not delivered");
export type InputWithdrawal = "cancelled" | "not_pending" | "unconfirmed";

export async function withdrawInput(
  client: Pick<HarnessRpcClient, "mutate">,
  sessionId: string,
  inputId: string,
): Promise<InputWithdrawal> {
  try {
    const reply = await client.mutate("input.cancel", {
      session_id: sessionId,
      input_id: inputId,
    });
    return reply?.input_id === inputId && reply.status === "cancelled" ? "cancelled" : "unconfirmed";
  } catch (error) {
    return error instanceof RpcError && error.codeName === "INPUT_NOT_PENDING" ? "not_pending" : "unconfirmed";
  }
}
