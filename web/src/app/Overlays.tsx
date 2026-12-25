import { Show } from "solid-js";
import { ConfirmHost } from "../components/ConfirmDialog.tsx";
import { Icon } from "../components/Icon.tsx";
import { createLazyPage, LazyDialog } from "../components/LazyPage.tsx";
import { ApprovalInbox } from "../features/approvals/ApprovalInbox.tsx";
import { HistorySearchDialog } from "../features/history/HistorySearchDialog.tsx";
import { RevertDialog } from "../features/revert/RevertDialog.tsx";
import { CreateSessionDialog } from "../features/sessions/CreateSessionDialog.tsx";
import { DeleteSessionDialog } from "../features/sessions/DeleteSessionDialog.tsx";
import { RenameSessionDialog } from "../features/sessions/RenameSessionDialog.tsx";
import { t } from "../i18n/translate.ts";
import { CommandPalette } from "./CommandPalette.tsx";
import { commandItems } from "./commands.ts";
import { useApp } from "./context.ts";
import { StopButton } from "./StopButton.tsx";

const receiptDialog = createLazyPage(() => import("../features/runs/RunReceiptDialog.tsx"));

/** Dialogs and layers over the page. */
export function Overlays() {
  const app = useApp();
  const {
    revert,
    activeSessions,
    approvalInboxOpen,
    archivedSessions,
    authSession,
    client,
    closeHistorySearch,
    closeReceipt,
    cmdOpen,
    fileDragging,
    historySearchSession,
    jumpToHistoryHit,
    openInboxSession,
    ready,
    running,
    newSession,
    sessionDeletion,
    sessionRename,
    setApprovalInboxOpen,
    setCmdOpen,
    shownReceipt,
    state,
  } = app;
  return (
    <>
      <Show when={fileDragging()}>
        <div class="drop-overlay" aria-hidden="true">
          <div class="drop-card">
            <Icon name="plus" size={20} />
            <span>{t("Drop to attach")}</span>
          </div>
        </div>
      </Show>
      <Show when={shownReceipt()} keyed>
        {(shown) => (
          <LazyDialog name={t("Usage of this turn")} page={receiptDialog} onClose={closeReceipt}>
            {({ RunReceiptDialog }) => (
              <RunReceiptDialog
                sessionId={shown.sessionId}
                runId={shown.runId}
                client={client}
                onClose={closeReceipt}
              />
            )}
          </LazyDialog>
        )}
      </Show>
      <Show when={approvalInboxOpen()}>
        <ApprovalInbox
          client={client}
          ready={ready()}
          onOpen={openInboxSession}
          onClose={() => setApprovalInboxOpen(false)}
        />
      </Show>
      <Show when={authSession() && !ready() && running()}>
        <div class="reconnect-stop" role="group" aria-label={t("Stop while offline")}>
          <span>{t("The connection is coming back. You can already stop the turn")}</span>
          <StopButton offline />
        </div>
      </Show>
      <Show when={historySearchSession()} keyed>
        {(sid) => (
          <HistorySearchDialog
            sessionId={sid}
            sessions={[...activeSessions(), ...archivedSessions()].map(({ session_id, title }) => ({
              session_id,
              title,
            }))}
            client={client}
            onClose={() => closeHistorySearch()}
            onJump={(hit) => jumpToHistoryHit(sid, hit)}
          />
        )}
      </Show>

      <Show when={cmdOpen()}>
        <CommandPalette items={commandItems(app)} onClose={() => setCmdOpen(false)} />
      </Show>

      <CreateSessionDialog newSession={newSession} workspaces={state().workspaces} />
      <DeleteSessionDialog deletion={sessionDeletion} />
      <RenameSessionDialog rename={sessionRename} />
      <RevertDialog revert={revert} />
      <ConfirmHost />
    </>
  );
}
