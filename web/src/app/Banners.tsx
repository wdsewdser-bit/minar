import { For, Show } from "solid-js";
import { ErrorText } from "../components/ErrorNote.tsx";
import { Icon } from "../components/Icon.tsx";
import { QuotaBanners } from "../features/usage/QuotaBanners.tsx";
import { quotaWarnings } from "../features/usage/quotaWarning.ts";
import { serverText } from "../i18n/serverText.ts";
import { t } from "../i18n/translate.ts";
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
          <span>{serverText(build.mismatch())}</span>
          <button type="button" onClick={() => window.location.reload()}>
            {t("Reload the page")}
          </button>
        </div>
      </Show>
      <Show when={authSession() && (recoveryPaused() || (ready() && bootstrap.timelineFailed()))}>
        <div class="banner warn" role="alert">
          <span>
            {t("{reason} Trying again only connects again, no message is sent twice.", {
              reason: recoveryPaused()
                ? t("The history could not be read several times, so automatic reconnecting is paused.")
                : t("The history is not up to date."),
            })}
          </span>
          <button
            type="button"
            onClick={() => {
              bootstrap.setTimelineFailed(false);
              void connectAndBootstrap();
            }}
          >
            {t("Connect again")}
          </button>
        </div>
      </Show>
      <Show when={authSession() && !recoveryPaused() && state().connection.status !== "connected"}>
        <div class="banner thin conn" role="status">
          <span class={`status-dot status-${state().connection.status}`} aria-hidden="true" />
          <span>
            {state().connection.status === "connecting"
              ? t("Connecting…")
              : t("Connection lost. Connecting again; missing messages are fetched afterwards")}
          </span>
        </div>
      </Show>
      <QuotaBanners warnings={quotaWarnings(activeEvents())} buckets={state().quotaBuckets} nowMs={usage.nowMs()} />
      <Show when={!authSession() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>{t("Not signed in. Pair this device first; if it is paired, wait for the connection")}</span>
        </div>
      </Show>
      <Show when={view() !== "chat" && actionFeedback() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>{serverText(actionFeedback())}</span>
          <button type="button" class="icon-btn" aria-label={t("Close")} onClick={() => setActionFeedback("")}>
            <Icon name="close" size={14} />
          </button>
        </div>
      </Show>
      <Show when={pairError() && !showLogin()}>
        <div role="alert" class="banner warn">
          <Icon name="alert" size={15} />
          <span>{serverText(pairError())}</span>
          <button type="button" class="icon-btn" aria-label={t("Close")} onClick={() => setPairError("")}>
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
              aria-label={t("Close this notice")}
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
