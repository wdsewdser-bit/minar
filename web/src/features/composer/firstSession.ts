import { t } from "../../i18n/translate.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError, RpcUnconfirmedError } from "../../rpc/codec.ts";
import type { NewSession } from "../../rpc/methods.ts";

/**
 * Home has no session id to retry against. A lost create receipt must be
 * confirmed with the same command AND business body, even if the directory,
 * default tier or title changed. This never sends a turn on its own.
 */
export class FirstSession {
  private pending?: { deviceId: string; params: NewSession; commandId: string };
  reset() {
    this.pending = undefined;
  }

  async create(client: Pick<HarnessRpcClient, "mutate">, deviceId: string, params: NewSession) {
    if (this.pending && this.pending.deviceId !== deviceId) this.reset();
    if (this.pending && this.pending.params.workspace_id !== params.workspace_id) {
      throw new Error(
        t(
          "It is not known whether the last session was created. Choose its working directory again, or open it from the list of sessions.",
        ),
      );
    }
    const attempt = this.pending ?? { deviceId, params, commandId: randomUuid() };
    this.pending = attempt;
    try {
      const res = await client.mutate("session.create", attempt.params, {
        commandId: attempt.commandId,
      });
      if (this.pending !== attempt) return;
      if (!res?.session_id) throw new RpcUnconfirmedError("session.create", t("The server gave no session ID"));
      this.reset();
      return { sessionId: res.session_id, title: attempt.params.title, seq: res.seq ?? "1" };
    } catch (err) {
      if (err instanceof RpcError && this.pending === attempt) this.reset();
      throw err;
    }
  }
}
