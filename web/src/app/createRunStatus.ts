import { createMemo } from "solid-js";
import type { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { ROUTE_CHECKING_HINT } from "../features/composer/createSendChecks.ts";
import { UNCONFIRMED_SEND_HINT } from "../features/composer/createSendState.ts";
import { providerAvailability } from "../features/providers/providerStatus.ts";
import { liveThinkingProgress, runActivity, THINKING, waitingSinceMs } from "../features/runs/runStatus.ts";
import { t } from "../i18n/translate.ts";
import { formatElapsed } from "../lib/format/time.ts";
import { oneLanguage } from "../lib/text.ts";
import { latestLiveBlockSeq, runPhaseLabel } from "../state/selectors.ts";
import type { AppState, DurableEvent, LiveBlock, SessionView, TierBindingTarget } from "../types.ts";
import type { createRpcBootstrap } from "./createRpcBootstrap.ts";

/** What the status line says: about the running turn, or why nothing can be sent. */
export function createRunStatus(deps: {
  state: () => AppState;
  ready: () => boolean;
  running: () => boolean;
  recoveryPaused: () => boolean;
  actionFeedback: () => string;
  activeSession: () => SessionView | null;
  activeSessionId: () => string | null;
  activeRunId: () => string | null;
  activeEvents: () => DurableEvent[];
  liveBlockList: () => LiveBlock[];
  pendingPermissions: () => readonly unknown[];
  composer: Pick<
    ReturnType<typeof createComposerSubmit>,
    "sending" | "sendingSince" | "currentUnconfirmedSend" | "routeChecking"
  >;
  bootstrap: Pick<ReturnType<typeof createRpcBootstrap>, "checkWaitExpired" | "providerStatus">;
  currentTarget: () => TierBindingTarget;
  runningSubagents: () => number;
  nowMs: () => number;
}) {
  const {
    state,
    ready,
    running,
    recoveryPaused,
    actionFeedback,
    activeSession,
    activeSessionId,
    activeRunId,
    activeEvents,
  } = deps;
  const { liveBlockList, pendingPermissions, composer, bootstrap, currentTarget, runningSubagents, nowMs } = deps;
  const waitingSince = createMemo(() => {
    const sid = activeSessionId();
    return sid ? waitingSinceMs(activeEvents(), activeRunId(), composer.sendingSince()[sid]) : null;
  });

  const waitingMeta = createMemo(() => {
    const since = waitingSince();
    if (!since) return null;
    const evs = activeEvents();
    const rid = activeRunId();
    const live = liveBlockList();
    const phase = runPhaseLabel(evs, rid, live.length > 0, latestLiveBlockSeq(live));
    const act = runActivity(evs, rid, runningSubagents());
    const liveProg = liveThinkingProgress(live);
    const lastOutputAtMs =
      act.lastOutputAtMs === null
        ? liveProg.lastLiveAtMs
        : liveProg.lastLiveAtMs === null
          ? act.lastOutputAtMs
          : Math.max(act.lastOutputAtMs, liveProg.lastLiveAtMs);
    return {
      since,
      phase,
      activity: act.activity,
      lastOutputAtMs,
      thinkingTokens: act.activity === THINKING ? liveProg.thinkingTokens : null,
    };
  });

  const waiting = createMemo(() => {
    const meta = waitingMeta();
    if (!meta) return null;
    const now = nowMs();
    return {
      seconds: Math.max(0, Math.floor((now - meta.since) / 1000)),
      phase: meta.phase,
      activity: meta.activity,
      thinkingTokens: meta.thinkingTokens,
      lastOutputSeconds:
        meta.lastOutputAtMs === null ? null : Math.max(0, Math.floor((now - meta.lastOutputAtMs) / 1000)),
    };
  });

  const statusLine = (elapsed = true) => {
    if (actionFeedback()) return oneLanguage(actionFeedback());
    if (composer.sending()) return t("Sending the message, waiting for the server…");
    if (composer.currentUnconfirmedSend()) return UNCONFIRMED_SEND_HINT;
    if (!ready()) {
      if (recoveryPaused()) return t("The history is not up to date, automatic reconnecting is paused");
      return state().connection.status === "connecting"
        ? t("Connecting. You can send as soon as the connection is there")
        : t("Connection lost. You can send again as soon as it is back");
    }
    if (pendingPermissions().length > 0) return t("Waiting for your approval: {n}", { n: pendingPermissions().length });
    if (!running()) {
      if (composer.routeChecking()) return ROUTE_CHECKING_HINT;
      if (
        bootstrap.checkWaitExpired() &&
        providerAvailability(bootstrap.providerStatus(currentTarget().provider_id)) === "checking"
      ) {
        return t("The sign-in check took too long. The server checks it when you send");
      }
      return activeSession() ? t("Idle") : "";
    }
    if (!elapsed) return t("Running");
    const w = waiting();
    return t("Running{time}{activity}", {
      time: w ? ` ${formatElapsed(w.seconds)}` : "",
      activity: w?.activity ? ` · ${w.activity}` : "",
    });
  };
  const announcedStatus = createMemo(() => statusLine(false));
  const statusTone = () =>
    !ready() || actionFeedback() || composer.sending()
      ? ""
      : pendingPermissions().length > 0
        ? " attn"
        : running()
          ? " run"
          : "";

  return { waiting, statusLine, announcedStatus, statusTone };
}
