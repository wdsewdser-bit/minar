import type { StateAction } from "../state/reducer.ts";
import { RpcError, rpcErrorText } from "./client.ts";

export function createSafeRpc(dispatch: (action: StateAction) => void) {
  async function safeRpc<T>(fn: () => Promise<T>): Promise<{ ok: true; value: T } | { ok: false }> {
    try {
      const value = await fn();
      return { ok: true, value };
    } catch (err) {
      if (err instanceof RpcError && err.isCapabilityUnsupported) {
        return { ok: false };
      }
      dispatch({
        type: "notice.push",
        message: rpcErrorText(err),
      });
      return { ok: false };
    }
  }
  return safeRpc;
}

export type SafeRpc = ReturnType<typeof createSafeRpc>;
