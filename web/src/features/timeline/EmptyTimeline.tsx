import { type JSX, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";

export function NoProviderHint(props: { onConfigure: () => void }) {
  return (
    <div class="empty-state">
      <Icon name="server" size={22} />
      <p>{t("There is no provider to use yet, so no conversation can start.")}</p>
      <button type="button" class="btn-primary" onClick={props.onConfigure}>
        {t("Set up a provider")}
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
          <p class="muted">{t("Loading the messages…")}</p>
        </div>
      }
    >
      <Show
        when={!(props.offline && props.hasSession)}
        fallback={
          <div class="empty-state" role="status">
            <p class="empty-title">{t("Offline")}</p>
            <p class="muted">
              {t(
                "The messages of this session are not on this device yet. They load when the connection is back. Sessions that you opened before can still be read.",
              )}
            </p>
          </div>
        }
      >
        {/* Reading `home` builds it, so it is read in this one place. */}
        <Show
          when={!props.hasSession}
          fallback={hint(t("Start a conversation"), t("Write a message below and send it."))}
        >
          {props.home ?? hint(t("No session chosen"), t("Choose a session, or write a message to start a new one."))}
        </Show>
      </Show>
    </Show>
  );
}
