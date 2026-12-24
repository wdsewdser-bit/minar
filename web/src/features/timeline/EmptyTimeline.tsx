import { type JSX, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";

export function NoProviderHint(props: { onConfigure: () => void }) {
  return (
    <div class="empty-state">
      <Icon name="server" size={22} />
      <p>还没有可用的供应商，暂时无法发起对话。</p>
      <button type="button" class="btn-primary" onClick={props.onConfigure}>
        去配置供应商
      </button>
    </div>
  );
}

/** Stands in for the messages of a timeline that has none, and says why. */
export function EmptyTimeline(props: {
  hasSession: boolean;
  loading?: boolean;
  offline?: boolean;
  home?: JSX.Element;
}) {
  const hint = (title: string, text: string) => (
    <div class="empty-state">
      <p class="empty-title">{title}</p>
      <p class="muted">{text}</p>
    </div>
  );
  return (
    <Show
      when={!props.loading || props.offline}
      fallback={
        <div class="empty-state" role="status">
          <span class="spinner" aria-hidden="true" />
          <p class="muted">正在加载历史消息…</p>
        </div>
      }
    >
      <Show
        when={!(props.offline && props.hasSession)}
        fallback={
          <div class="empty-state" role="status">
            <p class="empty-title">离线</p>
            <p class="muted">这个会话的历史还没加载到本机，恢复连接后会自动加载。其他已打开过的会话仍可浏览。</p>
          </div>
        }
      >
        {/* Reading `home` builds it, so it is read in this one place. */}
        <Show when={!props.hasSession} fallback={hint("开始对话", "在下方输入问题后发送。")}>
          {props.home ?? hint("未选择会话", "选择一个会话，或直接输入消息自动新建。")}
        </Show>
      </Show>
    </Show>
  );
}
