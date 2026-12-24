import { Icon } from "../components/Icon.tsx";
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
          ? "连接已断开，等待重新连接"
          : isUnsupported("turn.interrupt")
            ? "当前服务不支持停止"
            : running()
              ? "停止当前回合（后台子代理继续运行）"
              : "当前没有运行中的回合"
      }
      onClick={() => void runStop.stopRun()}
    >
      <Icon name="stop" size={14} />
      <span class="stop-text">
        {runStop.stopping() ? "正在停止…" : isUnsupported("turn.interrupt") ? "停止不可用" : "停止"}
      </span>
    </button>
  );
}
