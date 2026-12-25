import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { SessionRevisions } from "../../state/revisions.ts";
import type { SessionView } from "../../types.ts";

/** Changes one session on the server. A request names the last event it knows, so it never overwrites a newer change. */
export function sessionUpdater(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  sessionRevisions: SessionRevisions;
}) {
  const { client, safeRpc, sessionRevisions } = deps;
  return async (
    { session_id, lastSeq }: Pick<SessionView, "session_id" | "lastSeq">,
    patch: Record<string, unknown>,
  ) => {
    const res = await safeRpc(() =>
      client.mutate("session.update", {
        session_id,
        expected_seq: sessionRevisions.next(session_id, lastSeq),
        patch,
      }),
    );
    if (res.ok && res.value?.seq) sessionRevisions.acknowledge(session_id, res.value.seq);
    return res;
  };
}

export type UpdateSession = ReturnType<typeof sessionUpdater>;
