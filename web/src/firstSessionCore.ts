import { type HarnessRpcClient, RpcError, RpcUnconfirmedError } from "./rpcCore.ts";
import type { Tier } from "./types.ts";
import { randomUuid } from "./uuid.ts";

type Request = {
  workspace_id: string;
  title: string;
  baseline_tier: Tier;
  inherit_auto_selection: boolean;
  policy_id: string;
};

/**
 * Home has no session id to retry against. A lost create receipt must be
 * confirmed with the same command AND business body, even if the directory,
 * default tier or title changed. This never sends a turn on its own.
 */
export class FirstSession {
  private pending?: { deviceId: string; params: Request; commandId: string };
  reset() {
    this.pending = undefined;
  }

  async create(client: Pick<HarnessRpcClient, "mutate">, deviceId: string, params: Request) {
    if (this.pending && this.pending.deviceId !== deviceId) this.reset();
    if (this.pending && this.pending.params.workspace_id !== params.workspace_id) {
      throw new Error("上次新建结果未确认，请选回原工作目录，或从会话列表打开已建会话。");
    }
    const attempt = this.pending ?? { deviceId, params, commandId: randomUuid() };
    this.pending = attempt;
    try {
      const res = await client.mutate<{ session_id?: string; seq?: string }>("session.create", attempt.params, {
        commandId: attempt.commandId,
      });
      if (this.pending !== attempt) return;
      if (!res?.session_id) throw new RpcUnconfirmedError("session.create", "未收到会话编号");
      this.reset();
      return { sessionId: res.session_id, title: attempt.params.title, seq: res.seq ?? "1" };
    } catch (err) {
      if (err instanceof RpcError && this.pending === attempt) this.reset();
      throw err;
    }
  }
}
