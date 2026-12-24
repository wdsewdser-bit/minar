import { RpcError } from "./rpc.tsx";
import type { StateAction } from "./stateCore.ts";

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
        message:
          err instanceof RpcError ? `${err.method}: ${err.message}` : err instanceof Error ? err.message : String(err),
      });
      return { ok: false };
    }
  }
  return safeRpc;
}

export type SafeRpc = ReturnType<typeof createSafeRpc>;
