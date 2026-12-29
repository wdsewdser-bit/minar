import { Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { isLanEntry } from "../features/auth/pairing.ts";
import { PersistentCompanion } from "../features/companion/PersistentCompanion.tsx";
import { TitleButton } from "../features/sessions/TitleButton.tsx";
import { SubagentButtons } from "../features/subagents/SubagentButtons.tsx";
import { rich, t } from "../i18n/translate.ts";
import { connectionLabel } from "../lib/labels.ts";
import {
  inspectorOpenPref,
  inspectorTabPref,
  setInspectorOpenPref,
  setSidebarCollapsed,
  sidebarCollapsed,
} from "../lib/prefs.ts";
import { shortcut } from "../lib/shortcut.ts";
import { useApp } from "./context.ts";
import { StopButton } from "./StopButton.tsx";
import { titleDetails } from "./titleDetails.tsx";

/** The bar on top: where the user is, what waits for an answer, and the ways to the panels. */
export function AppHeader() {
  const app = useApp();
  const {
    activeSession,
    approvalInboxSupported,
    authSession,
    currentHostname,
    historySearchAvailable,
    inspectorData,
    leaveSettings,
    openHistorySearch,
    pendingBadge,
    pendingPermissions,
    ready,
    running,
    sessionActions,
    setApprovalInboxOpen,
    setCmdOpen,
    setSheet,
    state,
    subagents,
    toggleSubagentList,
    view,
  } = app;
  const topTitle = () =>
    view() === "settings" ? t("Settings") : activeSession() ? activeSession()!.title || t("Untitled session") : "Minar";
  return (
    <header class="topbar">
      <button
        type="button"
        class="icon-btn touch mobile-only"
        aria-label={view() === "settings" ? t("Back to the conversation") : t("List of sessions")}
        onClick={() => (view() === "settings" ? leaveSettings() : setSheet("sessions"))}
      >
        <Icon name={view() === "settings" ? "back" : "menu"} size={20} />
      </button>
      <Show when={view() === "chat" && sidebarCollapsed()}>
        <button
          type="button"
          class="icon-btn desktop-only side-expand"
          aria-label={t("Show the sidebar")}
          title={t("Show the sidebar ({key})", { key: shortcut("Ctrl+B") })}
          onClick={() => setSidebarCollapsed(false)}
        >
          <Icon name="sidebar" />
        </button>
      </Show>
      <span
        class={`status-dot status-${state().connection.status} mobile-only`}
        role="img"
        aria-label={t("Connection: {state}", { state: connectionLabel(state().connection.status) })}
      />
      <Show when={view() === "chat" && activeSession()}>
        <span
          class="top-ws crumb-dir mono desktop-only"
          title={activeSession()?.workspacePath ?? activeSession()?.workspaceId}
        >
          {activeSession()?.workspacePath ?? activeSession()?.workspaceId ?? "default"}
        </span>
        <span class="crumb-sep desktop-only" aria-hidden="true">
          /
        </span>
      </Show>
      <TitleButton title={topTitle()} details={view() === "chat" ? titleDetails(app) : undefined} />
      <Show when={view() === "chat" && running()}>
        <span class="live-chip desktop-only">
          <span class="s-dot run-dot dot-live" aria-hidden="true" />
          <span>{t("Running")}</span>
        </span>
      </Show>
      <span class="spacer" />
      <Show when={ready() && approvalInboxSupported()}>
        <button
          type="button"
          class="icon-btn touch approval-inbox-trigger"
          aria-label={t("Waiting for approval in all sessions{number}", {
            number: pendingBadge() ? t(": {n}", { n: pendingBadge() }) : "",
          })}
          title={t("Waiting for approval in all sessions")}
          onClick={() => {
            setSheet(null);
            setApprovalInboxOpen(true);
          }}
        >
          <Icon name="shield" size={18} />
          <Show when={pendingBadge()}>
            {(count) => (
              <span class="approval-badge" aria-hidden="true">
                {count()}
              </span>
            )}
          </Show>
        </button>
      </Show>
      <Show
        when={!isLanEntry(currentHostname()) && authSession()?.scopes.includes("manage") && authSession()?.csrf_token}
        keyed
      >
        {(csrf) => <PersistentCompanion csrf={csrf} />}
      </Show>
      <Show when={view() === "settings" && (running() || pendingPermissions().length > 0)}>
        <button
          type="button"
          class={`top-alert${pendingPermissions().length > 0 ? " attn" : ""}`}
          onClick={() => leaveSettings()}
        >
          <span class="s-dot" aria-hidden="true" />
          <span class="truncate">
            {t("{what} · back to the conversation", {
              what:
                pendingPermissions().length > 0
                  ? t("{n} waiting for your approval", { n: pendingPermissions().length })
                  : t("The session is running"),
            })}
          </span>
        </button>
        <Show when={running()}>
          <span class="desktop-only">
            <StopButton class="compact" />
          </span>
        </Show>
      </Show>
      <Show when={view() === "chat"}>
        <button
          type="button"
          class="top-pill desktop-only"
          title={t("Command palette ({key})", { key: shortcut("Ctrl+K") })}
          onClick={() => setCmdOpen(true)}
        >
          <span>
            {rich("{key} Commands", {
              key: (
                <span class="mono" style={{ "font-size": "11px" }}>
                  {shortcut("Ctrl+K")}
                </span>
              ),
            })}
          </span>
        </button>
        <Show when={activeSession()}>
          <button
            type="button"
            class="top-pill desktop-only"
            disabled={!ready() || sessionActions.forking()}
            title={t("Fork from here. The fork shares the prompt cache.")}
            onClick={() => void sessionActions.fork(undefined, t("this point"))}
          >
            <Icon name="fork" size={13} />
            <span>{sessionActions.forking() ? t("Forking…") : "Fork"}</span>
          </button>
        </Show>
        <Show when={historySearchAvailable()}>
          <button
            type="button"
            class="icon-btn touch"
            aria-label={t("Search the history")}
            title={t("Search the history ({key})", { key: shortcut("Ctrl+Shift+F") })}
            aria-keyshortcuts="Control+Shift+F Meta+Shift+F"
            disabled={!ready()}
            onClick={openHistorySearch}
          >
            <Icon name="search" size={17} />
          </button>
        </Show>
        <Show when={subagents.subagentCount() > 0}>
          <SubagentButtons
            running={subagents.runningSubagents()}
            total={subagents.subagentCount()}
            active={inspectorOpenPref() && inspectorTabPref() === "agents"}
            onOpen={toggleSubagentList}
          />
        </Show>
        <Show when={activeSession()}>
          <button
            type="button"
            class={`top-pill desktop-only insp-toggle${inspectorOpenPref() ? " active" : ""}`}
            aria-pressed={inspectorOpenPref()}
            aria-label={t("Show or hide the inspector")}
            title={t("Inspector: changes, context, jobs, ledger, automation ({key})", { key: shortcut("Ctrl+J") })}
            onClick={() => setInspectorOpenPref(!inspectorOpenPref())}
          >
            <Show when={inspectorData.totalDiffStats().count > 0}>
              <span class="mono diff-add-num">+{inspectorData.totalDiffStats().add}</span>
              <span class="mono diff-del-num">-{inspectorData.totalDiffStats().del}</span>
            </Show>
            <Icon name="panel" size={14} />
          </button>
        </Show>
        <button
          type="button"
          class="icon-btn touch mobile-only"
          aria-label={t("Session options")}
          onClick={() => setSheet("controls")}
        >
          <Icon name="more" size={20} />
          <Show when={pendingPermissions().length > 0}>
            <span class="badge-dot" aria-hidden="true" />
          </Show>
        </button>
      </Show>
    </header>
  );
}
