import { createSignal } from "solid-js";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import { interruptTurn } from "../../rpc/turn.ts";
import type { AuthSessionInfo, SessionView } from "../../types.ts";

const STOPPING_HINT = "正在停止…";

/** Stops the run of the open session. The request goes over HTTP, so it also works without the connection of the page. */
export function createRunStop(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  authSession: () => AuthSessionInfo | null;
  activeSession: () => SessionView | null;
  refreshSessionDirectory: () => Promise<boolean>;
  setActionFeedback: (message: string | ((now: string) => string)) => void;
}) {
  const { client, activeSession, setActionFeedback } = deps;
  const [stopInFlight, setStopInFlight] = createSignal<{ sessionId: string; runId: string }>();
  const stopping = () => !!stopInFlight() && stopInFlight()?.runId === activeSession()?.activeRunId;

  const stopRun = async () => {
    const session = activeSession();
    const auth = deps.authSession();
    if (!session?.activeRunId || !auth || stopping()) return;
    const stop = { sessionId: session.session_id, runId: session.activeRunId };
    setStopInFlight(stop);
    setActionFeedback(STOPPING_HINT);
    try {
      const res = await deps.safeRpc(() => interruptTurn(stop.sessionId, stop.runId, auth.csrf_token));
      if (stopInFlight() !== stop || activeSession()?.session_id !== stop.sessionId) return;
      if (activeSession()?.activeRunId !== stop.runId) {
        setActionFeedback((now) => (now === STOPPING_HINT ? "回合已结束" : now));
      } else if (!res.ok) {
        setActionFeedback("未能确认停止，请重试");
      } else if (res.value.status === "already_terminal") {
        setActionFeedback("回合已结束，等待同步");
        if (client.isConnected) void deps.refreshSessionDirectory();
      } else {
        setActionFeedback("已发送停止请求，正在收尾");
      }
    } finally {
      if (stopInFlight() === stop) setStopInFlight(undefined);
    }
  };

  return { stopInFlight, stopping, stopRun };
}
