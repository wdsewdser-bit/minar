import { For, Show } from "solid-js";
import { ErrorText } from "../components/ErrorNote.tsx";
import { Icon } from "../components/Icon.tsx";
import { QuotaBanners } from "../features/usage/QuotaBanners.tsx";
import { quotaWarnings } from "../features/usage/quotaWarning.ts";
import { zhOnly } from "../lib/text.ts";
import { useApp } from "./context.ts";

/** Notices over the page: a new build, the connection, quotas, and errors. */
export function Banners() {
  const {
    actionFeedback,
    activeEvents,
    authSession,
    bootstrap,
    build,
    connectAndBootstrap,
    dispatch,
    pairError,
    ready,
    recoveryPaused,
    setActionFeedback,
    setPairError,
    showLogin,
    state,
    usage,
    view,
  } = useApp();
  return (
    <div class="banners">
      <Show when={build.mismatch()}>
        <div class="banner warn" role="alert">
          <Icon name="alert" size={15} />
          <span>{zhOnly(build.mismatch())}</span>
          <button type="button" onClick={() => window.location.reload()}>
            刷新网页
          </button>
        </div>
      </Show>
      <Show when={authSession() && (recoveryPaused() || (ready() && bootstrap.timelineFailed()))}>
        <div class="banner warn" role="alert">
          <span>
            {recoveryPaused() ? "多次读取历史失败，自动重连已暂停。" : "未能同步历史。"}重试只会重新连接，不会重发消息。
          </span>
          <button
            type="button"
            onClick={() => {
              bootstrap.setTimelineFailed(false);
              void connectAndBootstrap();
            }}
          >
            重新连接
          </button>
        </div>
      </Show>
      <Show when={authSession() && !recoveryPaused() && state().connection.status !== "connected"}>
        <div class="banner thin conn" role="status">
          <span class={`status-dot status-${state().connection.status}`} aria-hidden="true" />
          <span>
            {state().connection.status === "connecting" ? "正在连接…" : "连接已断开，正在自动重连；恢复后自动补齐消息"}
          </span>
        </div>
      </Show>
      <QuotaBanners
        warnings={quotaWarnings(activeEvents())}
        buckets={state().quotaBuckets}
        current={usage.currentProvider()}
        nowMs={usage.nowMs()}
      />
      <Show when={!authSession() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>尚未登录：先配对；已配对请等待重新连接</span>
        </div>
      </Show>
      <Show when={view() !== "chat" && actionFeedback() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>{zhOnly(actionFeedback())}</span>
          <button type="button" class="icon-btn" aria-label="关闭" onClick={() => setActionFeedback("")}>
            <Icon name="close" size={14} />
          </button>
        </div>
      </Show>
      <Show when={pairError() && !showLogin()}>
        <div role="alert" class="banner warn">
          <Icon name="alert" size={15} />
          <span>{zhOnly(pairError())}</span>
          <button type="button" class="icon-btn" aria-label="关闭" onClick={() => setPairError("")}>
            <Icon name="close" size={14} />
          </button>
        </div>
      </Show>
      <For each={state().notices}>
        {(msg, idx) => (
          <div class="banner" role="alert">
            <Icon name="info" size={15} />
            <div class="banner-text">
              <ErrorText message={msg} />
            </div>
            <button
              type="button"
              class="icon-btn"
              aria-label="关闭此提示"
              onClick={() => dispatch({ type: "notice.clear", index: idx() })}
            >
              <Icon name="close" size={14} />
            </button>
          </div>
        )}
      </For>
    </div>
  );
}
