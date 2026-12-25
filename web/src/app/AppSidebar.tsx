import { Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { SettingsNav } from "../features/settings/SettingsNav.tsx";
import { t } from "../i18n/translate.ts";
import { connectionLabel } from "../lib/labels.ts";
import { setSidebarCollapsed } from "../lib/prefs.ts";
import { shortcut } from "../lib/shortcut.ts";
import type { AuthSessionInfo } from "../types.ts";
import { useApp } from "./context.ts";
import { SessionNav } from "./SessionNav.tsx";

export function SidebarFrame(props: {
  authSession: () => AuthSessionInfo | null;
  ready: () => boolean;
  children: import("solid-js").JSX.Element;
}) {
  const { authSession, ready } = props;
  return (
    <fieldset
      class="auth-controls"
      disabled={!authSession()}
      data-region="sidebar"
      data-offline={authSession() && !ready() ? "" : undefined}
      title={!authSession() ? t("Pair this device first, or wait for the connection") : ""}
    >
      {props.children}
    </fieldset>
  );
}

/** The column with the sessions, or with the sections of the settings. */
export function AppSidebar() {
  const { authSession, leaveSettings, ready, setCmdOpen, setSettingsSection, settingsSection, state, view } = useApp();
  return (
    <SidebarFrame authSession={authSession} ready={ready}>
      <aside class="sidebar" aria-label={t("Sidebar with the sessions")}>
        <div class="brand">
          <span class="logo" aria-hidden="true">
            M
          </span>
          <span class="brand-name">Minar</span>
          <span
            class={`status-dot status-${state().connection.status}`}
            role="img"
            aria-label={t("Connection: {state}", { state: connectionLabel(state().connection.status) })}
            title={t("Connection: {state}", { state: connectionLabel(state().connection.status) })}
          />
          <span class="spacer" />
          <Show when={view() === "chat"}>
            <button
              type="button"
              class="icon-btn"
              aria-label={t("Command palette")}
              title={t("Command palette ({key})", { key: shortcut("Ctrl+K") })}
              onClick={() => setCmdOpen(true)}
            >
              <Icon name="search" size={15} />
            </button>
            <button
              type="button"
              class="icon-btn"
              aria-label={t("Hide the sidebar")}
              title={t("Hide the sidebar ({key})", { key: shortcut("Ctrl+B") })}
              onClick={() => setSidebarCollapsed(true)}
            >
              <Icon name="sidebar" size={15} />
            </button>
          </Show>
        </div>
        <Show
          when={view() === "chat"}
          fallback={
            <>
              <button type="button" class="nav-item back-link" onClick={() => leaveSettings()}>
                <Icon name="back" />
                <span>{t("Back to the conversation")}</span>
              </button>
              <SettingsNav section={settingsSection()} onSection={setSettingsSection} />
            </>
          }
        >
          <SessionNav />
        </Show>
      </aside>
    </SidebarFrame>
  );
}
