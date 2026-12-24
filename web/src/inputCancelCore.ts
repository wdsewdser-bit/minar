import { type HarnessRpcClient, RpcError } from "./rpcCore.ts";

export const INPUT_CANCEL_METHOD = "input.cancel";
export const INPUT_WITHDRAWN_LABEL = "已撤回 · 未投递";
export type InputWithdrawal = "cancelled" | "not_pending" | "unconfirmed";

export function canWithdrawInput(
  methods: readonly string[],
  unsupported: Readonly<Record<string, boolean>>,
  scopes: readonly string[],
): boolean {
  return scopes.includes("send") && methods.includes(INPUT_CANCEL_METHOD) && !unsupported[INPUT_CANCEL_METHOD];
}

export async function withdrawInput(
  client: Pick<HarnessRpcClient, "mutate">,
  sessionId: string,
  inputId: string,
): Promise<InputWithdrawal> {
  try {
    const reply = await client.mutate<{ input_id: string; status: string }>(INPUT_CANCEL_METHOD, {
      session_id: sessionId,
      input_id: inputId,
    });
    return reply?.input_id === inputId && reply.status === "cancelled" ? "cancelled" : "unconfirmed";
  } catch (error) {
    return error instanceof RpcError && error.codeName === "INPUT_NOT_PENDING" ? "not_pending" : "unconfirmed";
  }
}
