import { Show } from "solid-js";
import { ApprovalCards } from "../features/approvals/ApprovalCards.tsx";
import { PermissionTag } from "../features/approvals/PermissionTag.tsx";
import { AttachmentPicker } from "../features/attachments/AttachmentPicker.tsx";
import { Composer } from "../features/composer/Composer.tsx";
import { SessionConstraintCard } from "../features/composer/SessionConstraintCard.tsx";
import { constraintPatch } from "../features/composer/sessionConstraint.ts";
import { ModelThinkingPill } from "../features/models/ModelThinkingPill.tsx";
import { ContextMeter } from "../features/usage/ContextMeter.tsx";
import { QuotaExpiry } from "../features/usage/QuotaExpiry.tsx";
import { shortcut } from "../lib/shortcut.ts";
import { useApp } from "./context.ts";

/** The input with everything around it: approvals, attachments, the model, and the status line. */
export function ComposerDock() {
  const {
    activeArchived,
    activeSession,
    activeSessionId,
    announcedStatus,
    blockedSendMessage,
    bootstrap,
    canManage,
    canUndoRevert,
    client,
    composer,
    controls,
    currentWindow,
    expiringQuota,
    handleUndoRevert,
    isUnsupported,
    lastRunUsage,
    openInspectorTab,
    pendingPermissions,
    pill,
    ready,
    reverting,
    running,
    scopes,
    sessionCrud,
    sessionRevisions,
    setActionFeedback,
    setComposerFocused,
    setSheet,
    statusLine,
    statusTone,
    subagentListOpen,
    subagents,
    targetInvalid,
    toggleSubagentList,
    usage,
    warmDecision,
  } = useApp();
  return (
    <div class="composer-dock col">
      <Show when={canUndoRevert()}>
        <div class="revert-undo" role="status">
          <span>已回退对话上下文，发送下一条消息前可以撤销。</span>
          <button
            type="button"
            class="btn-secondary"
            disabled={!ready() || reverting()}
            onClick={() => void handleUndoRevert()}
          >
            {reverting() ? "撤销中…" : "撤销回退"}
          </button>
        </div>
      </Show>
      <Composer
        approval={
          <ApprovalCards
            items={pendingPermissions()}
            submitting={sessionCrud.submittingPermissions()}
            unsupported={isUnsupported("permission.reply")}
            nowMs={usage.nowMs()}
            canManage={canManage()}
            onReply={(id, d, rule) => void sessionCrud.handlePermissionReply(id, d, rule)}
          />
        }
        attachments={
          <AttachmentPicker
            part="drafts"
            items={composer.attachmentDrafts.items()}
            onFiles={composer.attachmentDrafts.add}
            onRemove={composer.attachmentDrafts.remove}
            onRetry={composer.attachmentDrafts.retry}
            notice={composer.imageNotice()}
          />
        }
        attachButton={
          <AttachmentPicker
            part="button"
            items={composer.attachmentDrafts.items()}
            onFiles={composer.attachmentDrafts.add}
            onRemove={composer.attachmentDrafts.remove}
            onRetry={composer.attachmentDrafts.retry}
          />
        }
        hasAttachments={composer.attachmentDrafts.items().length > 0}
        attachmentsReady={composer.attachmentDrafts.ready()}
        onFiles={composer.attachmentDrafts.add}
        text={composer.composerText()}
        onText={composer.setComposerText}
        onCompositionChange={composer.setComposerComposing}
        onSubmit={composer.handleSendTurn}
        onFocus={() => {
          setComposerFocused(true);
          warmDecision();
        }}
        onBlur={() => setComposerFocused(false)}
        sending={composer.sending()}
        retrySend={!!composer.currentUnconfirmedSend()}
        disconnected={!ready()}
        onBlockedSend={(reason) => setActionFeedback(blockedSendMessage(reason))}
        sendUnsupported={!ready() || isUnsupported("turn.send")}
        routeChecking={composer.routeChecking()}
        running={running()}
        delivery={composer.delivery()}
        onDelivery={composer.setDelivery}
        stopping={composer.stopping()}
        stopUnsupported={isUnsupported("turn.interrupt")}
        onStop={() => void composer.handleStopRun()}
        ultra={
          activeSession()
            ? {
                enabled: activeSession()?.ultra === true,
                disabled: !ready() || sessionCrud.updatingSession() || isUnsupported("session.update"),
                onToggle: () => void sessionCrud.changeSession({ ultra: activeSession()?.ultra !== true }),
              }
            : undefined
        }
        left={
          <Show when={activeSession()}>
            <PermissionTag
              policyId={activeSession()?.policyId}
              disabled={!ready() || sessionCrud.updatingSession()}
              onPolicy={controls.onPolicy}
            />
          </Show>
        }
        right={
          <Show when={activeSession()}>
            <ModelThinkingPill {...pill} />
          </Show>
        }
      />
      <div class="composer-status">
        <Show when={activeSession()}>
          <ContextMeter
            window={currentWindow()}
            run={running() ? undefined : lastRunUsage()}
            usage={
              usage.contextUsage() ?? {
                context_tokens: null,
                context_window: null,
                used_percent: null,
                source: "none",
                provider_id: sessionCrud.currentTarget().provider_id,
                model_id: sessionCrud.currentTarget().model_id,
                observed_at_ms: 0,
              }
            }
            onClick={() => openInspectorTab("context")}
          />
        </Show>
        <span class={`status-live${statusTone()}`} aria-hidden="true">
          {statusLine()}
        </span>
        <span class="sr-only" role="status">
          {announcedStatus()}
        </span>
        <Show when={ready() && !isUnsupported("session.get") ? activeSessionId() : null} keyed>
          {(sid) => (
            <SessionConstraintCard
              routeKind={
                bootstrap.catalogState() === "loaded" && !targetInvalid()
                  ? bootstrap.providerStatus(sessionCrud.currentTarget().provider_id)?.kind
                  : undefined
              }
              canManage={canManage() && scopes().includes("send")}
              canEdit={
                canManage() &&
                !activeArchived() &&
                !running() &&
                !composer.sending() &&
                !isUnsupported("session.update")
              }
              load={() => client.call("session.get", { session_id: sid })}
              save={async (expected_seq, text) => {
                const out = await client.mutate("session.update", {
                  session_id: sid,
                  expected_seq,
                  patch: constraintPatch(text),
                });
                sessionRevisions.acknowledge(sid, out.seq);
              }}
            />
          )}
        </Show>
        <Show when={subagents.subagentCount() > 0}>
          <button
            type="button"
            class="status-link"
            aria-pressed={subagentListOpen()}
            title={`打开子代理面板（${shortcut("Ctrl+J")}）`}
            onClick={toggleSubagentList}
          >
            {subagents.runningSubagents() > 0
              ? `${subagents.runningSubagents()} 个子代理运行中`
              : `${subagents.subagentCount()} 个子代理`}
          </button>
        </Show>
        <span class="spacer" />
        <Show when={expiringQuota()}>{(ex) => <QuotaExpiry expiring={ex()} nowMs={usage.nowMs()} />}</Show>
        <button type="button" class="status-link mobile-only" onClick={() => setSheet("quota")}>
          额度
        </button>
      </div>
    </div>
  );
}
