import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import { interruptTurn } from "../../rpc/turn.ts";
import type { AuthSessionInfo, SessionView } from "../../types.ts";

const STOPPING = t("Stopping…");
const MESSAGES_LEFT = t("The turn has ended, its messages are still loading");
const TOLD_TO_STOP = t("The turn was told to stop and is finishing");
/** What the page says from the click on Stop until the end of the run arrives. */
export const STOP_HINTS: ReadonlySet<string> = new Set([STOPPING, MESSAGES_LEFT, TOLD_TO_STOP]);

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
    setActionFeedback(STOPPING);
    try {
      const res = await deps.safeRpc(() => interruptTurn(stop.sessionId, stop.runId, auth.csrf_token));
      if (stopInFlight() !== stop || activeSession()?.session_id !== stop.sessionId) return;
      if (activeSession()?.activeRunId !== stop.runId) {
        setActionFeedback((now) => (now === STOPPING ? t("The turn has ended") : now));
      } else if (!res.ok) {
        setActionFeedback(t("It is not known whether the turn stopped. Try again"));
      } else if (res.value.status === "already_terminal") {
        setActionFeedback(MESSAGES_LEFT);
        if (client.isConnected) void deps.refreshSessionDirectory();
      } else {
        setActionFeedback(TOLD_TO_STOP);
      }
    } finally {
      if (stopInFlight() === stop) setStopInFlight(undefined);
    }
  };

  return { stopInFlight, stopping, stopRun };
}
