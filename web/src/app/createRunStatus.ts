import { createMemo } from "solid-js";
import type { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { ROUTE_CHECKING_HINT } from "../features/composer/createSendChecks.ts";
import { UNCONFIRMED_SEND_HINT } from "../features/composer/createSendState.ts";
import { providerAvailability } from "../features/providers/providerStatus.ts";
import { liveThinkingProgress, runActivity, waitingSinceMs } from "../features/runs/runStatus.ts";
import { formatElapsed } from "../lib/format/time.ts";
import { zhOnly } from "../lib/text.ts";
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
      thinkingTokens: act.activity === "思考中" ? liveProg.thinkingTokens : null,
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
    if (actionFeedback()) return zhOnly(actionFeedback());
    if (composer.sending()) return "正在发送消息，等待服务端确认…";
    if (composer.currentUnconfirmedSend()) return UNCONFIRMED_SEND_HINT;
    if (!ready()) {
      if (recoveryPaused()) return "历史同步失败，自动重连已暂停";
      return state().connection.status === "connecting"
        ? "正在连接服务，连接就绪前无法发送"
        : "连接已断开，正在自动重连，重连前无法发送";
    }
    if (pendingPermissions().length > 0) return `等你批准 ${pendingPermissions().length} 项`;
    if (!running()) {
      if (composer.routeChecking()) return ROUTE_CHECKING_HINT;
      if (
        bootstrap.checkWaitExpired() &&
        providerAvailability(bootstrap.providerStatus(currentTarget().provider_id)) === "checking"
      ) {
        return "登录检查超时，发送时由服务端验证";
      }
      return activeSession() ? "空闲" : "";
    }
    if (!elapsed) return "运行中";
    const w = waiting();
    return `运行中${w ? ` ${formatElapsed(w.seconds)}` : ""}${w?.activity ? ` · ${w.activity}` : ""}`;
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
