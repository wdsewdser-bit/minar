import { SessionPanel } from "../features/sessions/SessionPanel.tsx";
import { QuotaIndicator } from "../features/usage/QuotaIndicator.tsx";
import { useApp } from "./context.ts";
import { GlobalActions } from "./GlobalActions.tsx";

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
    newSession,
    sessionActions,
    sessionDeletion,
    sessionRename,
    sessionFilter,
    setSessionFilter,
    showInspectorTab,
    state,
    systemHealth,
    usage,
    view,
  } = useApp();
  return (
    <>
      <SessionPanel
        parts={partitionedSessions()}
        activeSessionId={state().activeSessionId}
        nowMs={usage.sidebarNowMs()}
        creating={newSession.creating()}
        offline={!ready()}
        createUnsupported={isUnsupported("session.create")}
        canManage={canManage()}
        archivingId={sessionActions.archivingId()}
        deleting={sessionDeletion.deleting()}
        filter={sessionFilter()}
        onFilter={setSessionFilter}
        onCreate={() => leaveSettings(newSession.openDialog)}
        onSelect={(s) => leaveSettings(() => selectSession(s))}
        onArchive={(s, archive) => void sessionActions.archive(s, archive)}
        onRename={sessionRename.open}
        onDelete={sessionDeletion.open}
      />
      <GlobalActions
        health={systemHealth()}
        onOpenHealth={() => showInspectorTab("context")}
        quota={<QuotaIndicator {...quotaProps()} />}
        settingsActive={view() === "settings"}
        onSettings={() => (view() === "settings" ? leaveSettings() : openSettings())}
      />
    </>
  );
}
