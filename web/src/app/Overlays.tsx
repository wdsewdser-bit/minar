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
    cmdOpen,
    fileDragging,
    historySearchSession,
    jumpToHistoryHit,
    openInboxSession,
    ready,
    running,
    sessionCrud,
    setApprovalInboxOpen,
    setCmdOpen,
    setShownReceipt,
    shownReceipt,
    state,
  } = app;
  return (
    <>
      <Show when={fileDragging()}>
        <div class="drop-overlay" aria-hidden="true">
          <div class="drop-card">
            <Icon name="plus" size={20} />
            <span>松开即可添加为附件</span>
          </div>
        </div>
      </Show>
      <Show when={shownReceipt()} keyed>
        {(shown) => (
          <LazyDialog name="本轮用量明细" page={receiptDialog} onClose={() => setShownReceipt(undefined)}>
            {({ RunReceiptDialog }) => (
              <RunReceiptDialog
                sessionId={shown.sessionId}
                runId={shown.runId}
                client={client}
                onClose={() => setShownReceipt(undefined)}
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
        <div class="reconnect-stop" role="group" aria-label="断线停止">
          <span>消息连接正在恢复，仍可停止当前回合</span>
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

      <CreateSessionDialog
        open={sessionCrud.createModalOpen()}
        creating={sessionCrud.creating()}
        title={sessionCrud.createTitle()}
        onTitle={sessionCrud.setCreateTitle}
        wsMode={sessionCrud.createWsMode()}
        onWsMode={sessionCrud.setCreateWsMode}
        wsSelected={sessionCrud.createWsSelected()}
        onWsSelected={sessionCrud.setCreateWsSelected}
        wsCustom={sessionCrud.createWsCustom()}
        onWsCustom={sessionCrud.setCreateWsCustom}
        workspaces={state().workspaces}
        ultra={sessionCrud.createUltra()}
        onUltra={sessionCrud.setCreateUltra}
        error={sessionCrud.createError()}
        onClearError={() => sessionCrud.setCreateError("")}
        onClose={() => sessionCrud.setCreateModalOpen(false)}
        onSubmit={(e) => void sessionCrud.handleConfirmCreateSession(e)}
      />

      <DeleteSessionDialog
        target={sessionCrud.deleteTarget()}
        deleting={sessionCrud.deletingSession()}
        onClose={() => sessionCrud.setDeleteTarget(null)}
        onConfirm={() => void sessionCrud.confirmDeleteSession()}
      />

      <RenameSessionDialog
        open={!!sessionCrud.renameTarget()}
        text={sessionCrud.renameText()}
        renaming={sessionCrud.renaming()}
        onText={sessionCrud.setRenameText}
        onClose={() => sessionCrud.setRenameTarget(null)}
        onSubmit={(e) => void sessionCrud.confirmRename(e)}
      />

      <RevertDialog revert={revert} />
      <ConfirmHost />
    </>
  );
}
