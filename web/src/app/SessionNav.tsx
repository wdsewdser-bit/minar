import { GlobalActions, SessionPanel } from "../features/sessions/Sidebar.tsx";
import { QuotaIndicator } from "../features/usage/TopBar.tsx";
import { useApp } from "./context.ts";

/** The list of sessions with the actions below it, for the sidebar and for the sheet on a phone. */
export function SessionNav() {
  const {
    canManage,
    isUnsupported,
    leaveSettings,
    openSettings,
    partitionedSessions,
    quotaProps,
    ready,
    selectSession,
    sessionCrud,
    sessionFilter,
    setSessionFilter,
    showInspectorTab,
    state,
    usage,
    view,
  } = useApp();
  return (
    <>
      <SessionPanel
        parts={partitionedSessions()}
        activeSessionId={state().activeSessionId}
        nowMs={usage.sidebarNowMs()}
        creating={sessionCrud.creating()}
        offline={!ready()}
        createUnsupported={isUnsupported("session.create")}
        canManage={canManage()}
        archivingId={sessionCrud.archivingId()}
        deleting={sessionCrud.deletingSession()}
        filter={sessionFilter()}
        onFilter={setSessionFilter}
        onCreate={() => leaveSettings(sessionCrud.openCreateModal)}
        onSelect={(s) => leaveSettings(() => selectSession(s))}
        onArchive={(s, archive) => void sessionCrud.handleArchiveToggle(s, archive)}
        onRename={sessionCrud.requestRename}
        onDelete={sessionCrud.requestDeleteSession}
      />
      <GlobalActions
        health={usage.systemHealth()}
        onOpenHealth={() => showInspectorTab("context")}
        quota={<QuotaIndicator {...quotaProps()} />}
        settingsActive={view() === "settings"}
        onSettings={() => (view() === "settings" ? leaveSettings() : openSettings())}
      />
    </>
  );
}
