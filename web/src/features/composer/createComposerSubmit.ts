import { createMemo, createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { AuthSessionInfo, SessionView, TimelineMessage } from "../../types.ts";
import { createAttachmentDrafts } from "../attachments/createAttachmentDrafts.ts";
import type { ComposerDrafts, SubmittedDraft } from "./composerDrafts.ts";
import { type ContinueDeps, createContinue } from "./createContinue.ts";
import { createSendChecks, type SendCheckDeps } from "./createSendChecks.ts";
import { createSender, type SenderDeps } from "./createSender.ts";
import { createSendState } from "./createSendState.ts";
import type { FirstSession } from "./firstSession.ts";

interface ComposerDeps extends SenderDeps, SendCheckDeps, ContinueDeps {
  authSession: () => AuthSessionInfo | null;
  activeSession: () => SessionView | null;
  activeSessionId: () => string | null;
  activeArchived: () => boolean;
  firstSession: FirstSession;
  composerDrafts: ComposerDrafts;
  actionFeedback: () => string;
  setActionFeedback: (message: string | ((now: string) => string)) => void;
}

/** The field for the next message: its text, its files, and how both get to the server. */
export function createComposerSubmit(deps: ComposerDeps) {
  const { composerDrafts, setActionFeedback } = deps;
  const [composerComposing, setComposerComposing] = createSignal(false);
  const [delivery, setDelivery] = createSignal<"queue" | "steer">("queue");
  const draftSession = createMemo(() => deps.state().activeSessionId ?? undefined);
  const composerText = () => composerDrafts.get(draftSession());
  const setComposerText = (text: string) => composerDrafts.set(draftSession(), text);
  const attachmentDrafts = createAttachmentDrafts(
    () => deps.activeSession()?.session_id,
    () => deps.authSession()?.csrf_token ?? "",
    (message) => setActionFeedback(message),
  );

  const onConfirmed = (draft: SubmittedDraft) => composerDrafts.confirm(draft, attachmentDrafts.remove);
  const sends = createSendState({ ...deps, draftSession, onConfirmed });
  const { currentUnconfirmedSend, isSessionSending } = sends;
  const checks = createSendChecks({ ...deps, currentUnconfirmedSend });
  const { handleSendTurn } = createSender({
    ...deps,
    draftSession,
    delivery,
    attachmentDrafts,
    onConfirmed,
    sends,
    checks,
  });
  const { continuing, sendContinue } = createContinue({ ...deps, sends, checks });

  /** The home page stays open while a first message is written or on its way. */
  const keepHome = () => !draftSession() && (!!composerDrafts.get(undefined) || isSessionSending(""));

  const restoreWithdrawnDraft = (message: TimelineMessage) => {
    const sid = message.session_id;
    if (
      sid !== deps.activeSessionId() ||
      deps.view() !== "chat" ||
      deps.activeArchived() ||
      message.contentDeferred ||
      message.attachments?.length
    ) {
      setActionFeedback(
        t("This message cannot be put back here. Go to its session and check the text and the attachments."),
      );
      return;
    }
    if (
      currentUnconfirmedSend() ||
      composerComposing() ||
      isSessionSending(sid) ||
      attachmentDrafts.items().length ||
      !composerDrafts.restoreEmpty(sid, message.text)
    ) {
      setActionFeedback(t("There is a draft or a message on its way, so nothing was replaced. You can copy the text."));
      return;
    }
    setActionFeedback(t("Back in the draft, not sent"));
  };

  const resetAllDraftState = () => {
    deps.firstSession.reset();
    sends.reset();
    attachmentDrafts.clearAll();
    composerDrafts.clearOwner();
  };

  return {
    composerComposing,
    setComposerComposing,
    draftSession,
    composerText,
    setComposerText,
    attachmentDrafts,
    delivery,
    setDelivery,
    sending: sends.sending,
    sendingSince: sends.sendingSince,
    hasPendingSends: sends.hasPendingSends,
    currentUnconfirmedSend,
    reconcileUnconfirmedSends: sends.reconcileUnconfirmedSends,
    purgeSessionSendState: sends.forget,
    ...checks,
    handleSendTurn,
    continuing,
    sendContinue,
    keepHome,
    restoreWithdrawnDraft,
    resetAllDraftState,
  };
}
