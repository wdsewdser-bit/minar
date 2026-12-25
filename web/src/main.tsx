import { ErrorBoundary } from "solid-js";
import { render } from "solid-js/web";
import { App } from "./app/App.tsx";
import { t } from "./i18n/translate.ts";
import "./styles/index.css";

const root = document.getElementById("root");
if (root) {
  render(
    () => (
      <ErrorBoundary
        fallback={(err, reset) => {
          console.error("[Minar ErrorBoundary]", err);
          return (
            <main class="empty-state" role="alert">
              <p class="empty-title">{t("The page cannot be shown right now")}</p>
              <p>
                {t("Restoring the page sends no message again. Look at the history before you send something again.")}
              </p>
              <button type="button" class="btn-primary" onClick={reset}>
                {t("Restore the page")}
              </button>
              <button type="button" class="btn-link" onClick={() => window.location.reload()}>
                {t("Load again")}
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
