import { createMemo, createSignal } from "solid-js";
import type { Can } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type { AppState, SessionView } from "../../types.ts";
import type { UpdateSession } from "./sessionUpdate.ts";

/** What one click does to a session: archive, branch off, pin. */
export function createSessionActions(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  can: Can;
  activeSession: () => SessionView | null;
  activeSessions: () => SessionView[];
  updateSession: UpdateSession;
  refreshSessionDirectory: () => Promise<boolean>;
  setSessionFilter: (filter: "active") => void;
  leaveSettings: () => void;
  setActionFeedback: (message: string) => void;
}) {
  const { client, safeRpc, dispatch, activeSession, setActionFeedback } = deps;
  const [archivingId, setArchivingId] = createSignal<string | null>(null);
  const [forking, setForking] = createSignal(false);

  const archive = async (sess: SessionView, archived: boolean) => {
    if (archivingId()) return;
    if (archived && sess.activeRunId) {
      setActionFeedback("该会话正在运行回合，请先停止后再归档");
      return;
    }
    setArchivingId(sess.session_id);
    try {
      const res = await deps.updateSession(sess, { archived });
      if (!res.ok) return;
      if (!archived) {
        deps.setSessionFilter("active");
        dispatch({ type: "session.select", sessionId: sess.session_id });
      } else if (deps.state().activeSessionId === sess.session_id) {
        const next = deps.activeSessions().find((s) => s.session_id !== sess.session_id);
        if (next) dispatch({ type: "session.select", sessionId: next.session_id });
      }
      void deps.refreshSessionDirectory();
      setActionFeedback(archived ? "会话已归档，可在“已归档”筛选里找到" : "会话已取消归档");
    } finally {
      setArchivingId(null);
    }
  };

  const canFork = createMemo(() => deps.ready() && !!activeSession() && deps.can("session.fork"));
  /** Branches off the open session, at one event or at its end. `label` names that place in the title. */
  const fork = async (fromSeq?: string, label?: string) => {
    const s = activeSession();
    if (!s || forking()) return;
    if (!canFork()) {
      setActionFeedback("当前服务暂未开启会话分支功能");
      return;
    }
    setForking(true);
    try {
      const baseTitle = (s.title || "会话").replace(/^⑂\s*分支：/, "");
      const title = `⑂ 分支：${baseTitle}${label ? ` (${label})` : ""}`;
      const res = await safeRpc(() =>
        client.mutate("session.fork", {
          session_id: s.session_id,
          ...(fromSeq ? { from_seq: fromSeq } : {}),
          title,
        }),
      );
      if (res.ok && res.value?.session_id) {
        const forkTitle = res.value.title ?? title;
        deps.setSessionFilter("active");
        dispatch({ type: "session.select", sessionId: res.value.session_id, title: forkTitle });
        deps.leaveSettings();
        void deps.refreshSessionDirectory();
        setActionFeedback(`已创建独立分支「${forkTitle}」（共享 KV-Cache 前缀）`);
      }
    } finally {
      setForking(false);
    }
  };

  const togglePin = async (target_kind: "message" | "file_slice" | "note", target_id: string, pinned: boolean) => {
    const s = activeSession();
    if (!s) return;
    await safeRpc(() => client.mutate("pin.toggle", { session_id: s.session_id, target_kind, target_id, pinned }));
  };

  return { archivingId, archive, forking, fork, togglePin };
}
