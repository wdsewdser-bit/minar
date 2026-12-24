import { createSignal } from "solid-js";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type { SessionRevisions } from "../../state/revisions.ts";
import type { AppState, SessionView } from "../../types.ts";
import type { ComposerDrafts } from "../composer/composerDrafts.ts";

/** Deleting a session for good, after a question in a dialog. */
export function createSessionDeletion(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  canManage: () => boolean;
  composerDrafts: ComposerDrafts;
  sessionRevisions: SessionRevisions;
  purgeSessionCaches: (sessionId: string) => void;
  setActionFeedback: (message: string) => void;
}) {
  const { client, safeRpc, setActionFeedback } = deps;
  const [target, setTarget] = createSignal<Pick<SessionView, "session_id" | "title" | "lastSeq"> | null>(null);
  const [deleting, setDeleting] = createSignal(false);
  const close = () => setTarget(null);

  const open = ({ session_id, title, lastSeq, activeRunId }: SessionView) => {
    if (activeRunId) {
      setActionFeedback("该会话正在运行回合，请先停止后再删除");
      return;
    }
    if (!deps.canManage()) {
      setActionFeedback("当前设备缺少管理（manage）权限，无法删除会话");
      return;
    }
    setTarget({ session_id, title, lastSeq });
  };

  const confirm = async () => {
    const session = target();
    if (!session || deleting()) return;
    const { session_id, lastSeq } = session;
    setDeleting(true);
    try {
      const res = await safeRpc(() =>
        client.mutate("session.delete", { session_id, expected_seq: deps.sessionRevisions.next(session_id, lastSeq) }),
      );
      if (res.ok) {
        deps.composerDrafts.forget(session_id);
        deps.purgeSessionCaches(session_id);
        deps.dispatch({ type: "session.deleted", sessionId: session_id });
        if (!deps.state().activeSessionId && client.isConnected) {
          void safeRpc(() => client.setTimelineSession(null));
        }
        setActionFeedback("会话已永久删除");
      }
      close();
    } finally {
      setDeleting(false);
    }
  };

  return { target, open, close, deleting, confirm };
}
