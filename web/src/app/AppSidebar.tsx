import { Show } from "solid-js";
import { Icon } from "../components/ui.tsx";
import { SettingsNav } from "../features/settings/SettingsNav.tsx";
import { connectionLabel } from "../features/usage/TopBar.tsx";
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
      title={!authSession() ? "先配对或等待重新连接" : ""}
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
      <aside class="sidebar" aria-label="会话侧栏">
        <div class="brand">
          <span class="logo" aria-hidden="true">
            M
          </span>
          <span class="brand-name">Minar</span>
          <span class="brand-ver mono">Studio v2</span>
          <span
            class={`status-dot status-${state().connection.status}`}
            role="img"
            aria-label={`连接：${connectionLabel(state().connection.status)}`}
            title={`连接：${connectionLabel(state().connection.status)}`}
          />
          <span class="spacer" />
          <Show when={view() === "chat"}>
            <button
              type="button"
              class="icon-btn"
              aria-label="全局命令面板"
              title={`全局命令面板（${shortcut("Ctrl+K")}）`}
              onClick={() => setCmdOpen(true)}
            >
              <Icon name="search" size={15} />
            </button>
            <button
              type="button"
              class="icon-btn"
              aria-label="收起侧栏"
              title={`收起侧栏（${shortcut("Ctrl+B")}）`}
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
                <span>返回对话</span>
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
