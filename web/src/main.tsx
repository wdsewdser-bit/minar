import { ErrorBoundary } from "solid-js";
import { render } from "solid-js/web";
import { App } from "./app/App.tsx";
import "./styles/base.css";
import "./styles/studio-v2.css";
import "./styles/settings-v2.css";

const root = document.getElementById("root");
if (root) {
  render(
    () => (
      <ErrorBoundary
        fallback={(err, reset) => {
          console.error("[Minar ErrorBoundary]", err);
          return (
            <main class="empty-state" role="alert">
              <p class="empty-title">页面暂时无法显示</p>
              <p>恢复页面不会重发消息。请先核对历史记录，再决定是否重试发送。</p>
              <button type="button" class="btn-primary" onClick={reset}>
                恢复页面
              </button>
              <button type="button" class="btn-link" onClick={() => window.location.reload()}>
                重新加载
              </button>
            </main>
          );
        }}
      >
        <App />
      </ErrorBoundary>
    ),
    root,
  );
}
