import { Show } from "solid-js";
import { ApprovalCards } from "../features/approvals/ApprovalCards.tsx";
import { PermissionTag } from "../features/approvals/PermissionTag.tsx";
import { AttachmentPicker } from "../features/attachments/AttachmentPicker.tsx";
import { Composer } from "../features/composer/Composer.tsx";
import { SessionConstraintCard } from "../features/composer/SessionConstraintCard.tsx";
import { constraintPatch } from "../features/composer/sessionConstraint.ts";
import { ModelThinkingPill } from "../features/models/ModelThinkingPill.tsx";
import { ContextMeter } from "../features/usage/ContextMeter.tsx";
import { lifetimeShortLabel } from "../features/usage/lifetimeUsage.ts";
import { QuotaExpiry } from "../features/usage/QuotaExpiry.tsx";
import { count, t } from "../i18n/translate.ts";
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
    canManage,
    client,
    composer,
    controls,
    currentWindow,
    expiringQuota,
    isUnsupported,
    lastRunUsage,
    openInspectorTab,
    pendingPermissions,
    pill,
    ready,
    revert,
    running,
    runStop,
    scopes,
    changeSession,
    currentTarget,
    replyPermission,
    submittingPermissions,
    updatingSession,
    sessionRevisions,
    setActionFeedback,
    setComposerFocused,
    setSheet,
    statusLine,
    statusTone,
    subagentListOpen,
    subagents,
    toggleSubagentList,
    usage,
    warmDecision,
  } = useApp();
  return (
    <div class="composer-dock col">
      <Show when={revert.canUndo()}>
        <div class="revert-undo" role="status">
          <span>{t("The conversation went back. You can undo this until you send the next message.")}</span>
          <button
            type="button"
            class="btn-secondary"
            disabled={!ready() || revert.reverting()}
            onClick={() => void revert.undo()}
          >
            {revert.reverting() ? t("Undoing…") : t("Undo going back")}
          </button>
        </div>
      </Show>
      <Composer
        approval={
          <ApprovalCards
            items={pendingPermissions()}
            submitting={submittingPermissions()}
            unsupported={isUnsupported("permission.reply")}
            nowMs={usage.nowMs()}
            canManage={canManage()}
            onReply={(id, d, rule) => void replyPermission(id, d, rule)}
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
        stopping={runStop.stopping()}
        stopUnsupported={isUnsupported("turn.interrupt")}
        onStop={() => void runStop.stopRun()}
        ultra={
          activeSession()
            ? {
                enabled: activeSession()?.ultra === true,
                disabled: !ready() || updatingSession() || isUnsupported("session.update"),
                onToggle: () => void changeSession({ ultra: activeSession()?.ultra !== true }),
              }
            : undefined
        }
        left={
          <Show when={activeSession()}>
            <PermissionTag
              policyId={activeSession()?.policyId}
              disabled={!ready() || updatingSession()}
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
                provider_id: currentTarget().provider_id,
                model_id: currentTarget().model_id,
                observed_at_ms: 0,
              }
            }
            onClick={() => openInspectorTab("context")}
          />
        </Show>
        <Show when={usage.lifetimeUsage()}>
          {(u) => (
            <button
              type="button"
              class="status-link session-total-pill"
              title={t("Session usage, including subagents")}
              onClick={() => openInspectorTab("context")}
            >
              {lifetimeShortLabel(u())}
            </button>
          )}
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
            title={t("Open the subagents ({key})", { key: shortcut("Ctrl+J") })}
            onClick={toggleSubagentList}
          >
            {subagents.runningSubagents() > 0
              ? count(subagents.runningSubagents(), "{n} subagent running", "{n} subagents running")
              : t("Subagents")}
          </button>
        </Show>
        <span class="spacer" />
        <Show when={expiringQuota()}>{(ex) => <QuotaExpiry expiring={ex()} nowMs={usage.nowMs()} />}</Show>
        <button type="button" class="status-link mobile-only" onClick={() => setSheet("quota")}>
          {t("Quota")}
        </button>
      </div>
    </div>
  );
}
