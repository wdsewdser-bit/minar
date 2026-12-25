import { Icon } from "../components/Icon.tsx";
import { t } from "../i18n/translate.ts";
import { useApp } from "./context.ts";

/** Stops the running turn. `offline`: also while the message connection is down, because stopping has its own way to the server. */
export function StopButton(props: { class?: string; offline?: boolean }) {
  const { isUnsupported, ready, running, runStop } = useApp();
  return (
    <button
      type="button"
      class={`stop-btn ${running() ? "active" : ""} ${props.class ?? ""}`}
      disabled={(!props.offline && !ready()) || runStop.stopping() || !running() || isUnsupported("turn.interrupt")}
      title={
        !props.offline && !ready()
          ? t("No connection. Waiting for it to come back")
          : isUnsupported("turn.interrupt")
            ? t("This server cannot stop a turn")
            : running()
              ? t("Stop the turn (subagents in the background go on)")
              : t("No turn is running")
      }
      onClick={() => void runStop.stopRun()}
    >
      <Icon name="stop" size={14} />
      <span class="stop-text">
        {runStop.stopping() ? t("Stopping…") : isUnsupported("turn.interrupt") ? t("Cannot stop") : t("Stop")}
      </span>
    </button>
  );
}
