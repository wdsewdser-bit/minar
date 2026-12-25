import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { omitKey } from "../../lib/record.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError } from "../../rpc/codec.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type { PermissionDecision, PermissionRule } from "../../types.ts";
import { permissionReplyFeedback } from "./approvals.ts";

/** The answers to the requests for approval of the open session. */
export function createPermissionReplies(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  dispatch: (action: StateAction) => void;
  setActionFeedback: (message: string) => void;
}) {
  const { client, safeRpc, dispatch, setActionFeedback } = deps;
  const [submittingPermissions, setSubmitting] = createSignal<Record<string, boolean>>({});

  const replyPermission = async (permissionId: string, decision: PermissionDecision, rule?: PermissionRule) => {
    let expired = false;
    setSubmitting((prev) => ({ ...prev, [permissionId]: true }));
    try {
      const reply = await safeRpc(() =>
        client
          .mutate(
            "permission.reply",
            { permission_id: permissionId, decision, ...(rule ? { rule } : {}) },
            { dedupeKey: `permission.reply:${permissionId}` },
          )
          .catch((err) => {
            if (err instanceof RpcError && err.codeName === "NOT_FOUND") {
              expired = true;
              dispatch({ type: "permission.expired", permissionId });
              setActionFeedback(t("This request is no longer waiting"));
              return;
            }
            throw err;
          }),
      );
      if (reply.ok && !expired) setActionFeedback(permissionReplyFeedback(decision));
    } finally {
      setSubmitting((prev) => omitKey(prev, permissionId));
    }
  };

  return { submittingPermissions, replyPermission };
}
