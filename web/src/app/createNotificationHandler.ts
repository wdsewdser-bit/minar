import type { Setter } from "solid-js";
import type { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { restartChildPollOnDispatch } from "../features/subagents/childView.ts";
import type { createSubagentSync } from "../features/subagents/createSubagentSync.ts";
import { boardChanged } from "../features/subagents/subagentPoll.ts";
import type { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import { notifyPref } from "../lib/prefs.ts";
import type { HarnessRpcClient, RpcNotification } from "../rpc/client.ts";
import type { SafeRpc } from "../rpc/safeRpc.ts";
import type { StateAction } from "../state/actions.ts";
import { needsPartBaseline } from "../state/applyEvent.ts";
import type { AppState, DurableEvent } from "../types.ts";
import { evaluateAwayNotification, nextUnreadCount } from "./awayNotify.ts";
import type { createUnreadTitle } from "./createUnreadTitle.ts";

/** What the messages of the server mean for the parts beside the store. */
export function createNotificationHandler(deps: {
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  safeRpc: SafeRpc;
  unread: ReturnType<typeof createUnreadTitle>;
  setActionFeedback: Setter<string>;
  agentsTabOpen: () => boolean;
  openSession: (sessionId: string) => void;
  forgetSession: (sessionId: string) => void;
  onLoginRevoked: () => void;
  /** Made later, with the client whose messages arrive here. */
  later: () => {
    client: HarnessRpcClient;
    composer: Pick<ReturnType<typeof createComposerSubmit>, "keepHome" | "reconcileUnconfirmedSends">;
    subagents: Pick<ReturnType<typeof createSubagentSync>, "childView" | "refreshSubagents" | "restartChildPoll">;
    usage: Pick<ReturnType<typeof createUsagePolling>, "noteStreamActivity" | "setUsageRefreshPending">;
    refreshProviders: () => Promise<unknown>;
  };
}) {
  const { state, dispatch, safeRpc, unread, setActionFeedback, later } = deps;

  /** For a user who looks elsewhere: the number in the title, and a system notification when that is switched on. */
  const notifyAway = (event: DurableEvent) => {
    const hidden = typeof document !== "undefined" && document.hidden;
    const decision = evaluateAwayNotification({
      event,
      hidden,
      notifyEnabled: notifyPref(),
      permission: typeof Notification === "undefined" ? "unsupported" : Notification.permission,
      sessionTitle: state().sessions[event.stream_id]?.title,
    });
    if (decision?.countUnread) unread.set(nextUnreadCount(unread.count(), { hidden, decision }));
    if (!decision?.shouldNotify || typeof Notification !== "function") return;
    try {
      const notification = new Notification(decision.title, { body: decision.body });
      notification.onclick = () => {
        window.focus();
        deps.openSession(decision.sessionId);
        notification.close();
      };
    } catch {
      /* Some browsers have the class and still refuse the call. */
    }
  };

  const forgetDeleted = (event: DurableEvent) => {
    if (event.type === "session.deleted" && typeof event.data.session_id === "string")
      deps.forgetSession(event.data.session_id);
  };

  const onEvent = (event: DurableEvent) => {
    const { client, composer, subagents, usage, refreshProviders } = later();
    if (needsPartBaseline(state().sessions[event.stream_id], event)) {
      void safeRpc(() => client.rebaselineTimeline());
      return;
    }
    notifyAway(event);
    forgetDeleted(event);
    composer.reconcileUnconfirmedSends([event]);
    if (event.stream_id === state().activeSessionId) {
      if (event.type === "run.started") setActionFeedback("");
      if (event.type === "run.finished")
        setActionFeedback((prev) =>
          /正在停止|正在收尾|等待同步|finalizing/.test(prev)
            ? event.data.status === "cancelled"
              ? "已停止"
              : "回合已结束"
            : prev,
        );
    }
    dispatch({ type: "event.received", event, keepHome: composer.keepHome() });
    // The event may have changed which session is open.
    if (event.stream_id === state().activeSessionId) {
      if (boardChanged(event.type) && deps.agentsTabOpen()) void subagents.refreshSubagents(event.stream_id, true);
      if (event.type === "subagent.started" || event.type === "subagent.completed" || event.type === "subagent.failed")
        restartChildPollOnDispatch(event, subagents.childView(), subagents.restartChildPoll);
    }
    if (
      (event.type === "provider.warning" && event.data?.code !== "PROVIDER_RETRYING") ||
      event.type === "run.finished"
    )
      void safeRpc(refreshProviders);
    if (event.type === "run.finished" || event.type === "context.activated" || event.type === "context.usage")
      usage.setUsageRefreshPending(true);
  };

  return (note: RpcNotification) => {
    switch (note.type) {
      case "baseline.commit":
        note.baseline.timeline.forEach(forgetDeleted);
        later().composer.reconcileUnconfirmedSends(note.baseline.timeline);
        dispatch({ ...note, keepHome: later().composer.keepHome() });
        break;
      case "event":
        onEvent(note.event);
        break;
      case "stream.snapshot":
        later().usage.noteStreamActivity(note.block.session_id);
        dispatch({ type: "stream.snapshot", block: note.block });
        break;
      case "server.warning":
        if (note.warning?.code === "SESSION_REVOKED") deps.onLoginRevoked();
        else dispatch({ type: "notice.push", message: "Server warning: " + JSON.stringify(note.warning) });
        break;
    }
  };
}
