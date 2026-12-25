import { batch } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { ARCHIVED_SEND_HINT } from "../../lib/errors.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError, RpcUnconfirmedError } from "../../rpc/codec.ts";
import { type ComposerSendParams, isTransientDisconnectError, sendComposerDraft } from "../../rpc/turn.ts";
import type { StateAction } from "../../state/actions.ts";
import type { SessionRevisions } from "../../state/revisions.ts";
import type { AppState, AuthSessionInfo, SessionView } from "../../types.ts";
import { PICTURES_LEFT_OUT } from "../attachments/attachments.ts";
import type { createAttachmentDrafts } from "../attachments/createAttachmentDrafts.ts";
import type { ComposerDrafts, SubmittedDraft } from "./composerDrafts.ts";
import { ROUTE_CHECKING_HINT, type SendChecks } from "./createSendChecks.ts";
import type { PendingSend, SendState } from "./createSendState.ts";

const SLOW_SEND_HINT = t(
  "Waiting for the server to confirm the message (longer while the history is loading). Do not send it twice…",
);
const SLOW_SEND_MS = 3000;

/** A message between the click and the answer of the server. */
interface Outgoing {
  /** Where it goes. Empty until the first message of the home page has a session. */
  session: string;
  draft: SubmittedDraft;
  attachmentIds: string[];
  hasStagedFiles: boolean;
  delivery: ComposerSendParams["delivery"];
  /** Whose drafts the page held at the click. After a change of the login the message must not go on. */
  owner: string | undefined;
  connection: NonNullable<HarnessRpcClient["initResult"]>;
}

export interface SenderDeps {
  client: HarnessRpcClient;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  view: () => "chat" | "settings";
  authSession: () => AuthSessionInfo | null;
  activeSession: () => SessionView | null;
  creating: () => boolean;
  isUnsupported: (method: string) => boolean;
  composerDrafts: ComposerDrafts;
  sessionRevisions: SessionRevisions;
  homeWorkspace: () => string;
  createDefaultSession: (deviceId: string) => Promise<{ sessionId: string; title: string; seq: string } | undefined>;
  refreshSessionDirectory: () => Promise<boolean>;
  setSessionFilter: (filter: "active") => void;
  setSheet: (sheet: null) => void;
  setActionFeedback: (message: string | ((now: string) => string)) => void;
  getDraftOwner: () => string | undefined;
}

/** Sends what is in the field, and first makes a session for it when there is none. */
export function createSender(
  deps: SenderDeps & {
    draftSession: () => string | undefined;
    delivery: () => ComposerSendParams["delivery"];
    attachmentDrafts: ReturnType<typeof createAttachmentDrafts>;
    onConfirmed: (draft: SubmittedDraft) => void;
    sends: SendState;
    checks: SendChecks;
  },
) {
  const { client, state, activeSession, composerDrafts, attachmentDrafts, draftSession, sends, checks } = deps;
  const { setActionFeedback } = deps;

  /** Why the message stays here. A retry only asks after a message that passed the checks before. */
  const refusal = (retry: PendingSend | undefined): string | undefined => {
    if (sends.sending()) return checks.blockedSendMessage("sending");
    if (!deps.ready()) return checks.blockedSendMessage("disconnected");
    if (deps.isUnsupported("turn.send")) return checks.blockedSendMessage("unsupported");
    if (!retry) {
      const attachments = attachmentDrafts.items();
      if (checks.routeChecking()) return ROUTE_CHECKING_HINT;
      if (activeSession()?.archived) return ARCHIVED_SEND_HINT;
      if (!composerDrafts.get(draftSession()).trim() && !attachments.length)
        return t("Write a message or add an attachment first");
      if (!attachmentDrafts.ready()) return t("Wait for the uploads, or try the failed ones again");
      const notice = attachments.some((a) => a.file.type.startsWith("image/")) && checks.imageNotice();
      if (notice && notice !== PICTURES_LEFT_OUT) return notice;
    }
    const device = client.initResult?.device.id;
    if (!device || device !== deps.authSession()?.device_id)
      return t("The sign-in has changed, so the message was not sent. Connect again.");
    if (!activeSession() && deps.creating()) return t("The session is being created. Send when it is there.");
  };

  /** Makes a session for the first message and moves the message there. False when it cannot go on; the page says why. */
  const openFirstSession = async (message: Outgoing): Promise<boolean> => {
    const { connection, owner } = message;
    const workspace = deps.homeWorkspace();
    const created = await deps.createDefaultSession(connection.device.id);
    if (!created) return false;
    if (owner !== deps.getDraftOwner() || connection.device.id !== deps.authSession()?.device_id) {
      setActionFeedback(t("The signed-in device has changed, so nothing more was sent."));
      return false;
    }
    const { sessionId, title } = created;
    const switched = !!draftSession() && draftSession() !== sessionId;
    const canContinue = !switched && workspace === deps.homeWorkspace() && deps.view() === "chat";
    deps.sessionRevisions.acknowledge(sessionId, created.seq);
    batch(() => {
      if (composerDrafts.moveUnassigned(sessionId)) message.draft = { ...message.draft, session: sessionId };
      sends.move(message.session, sessionId);
      message.session = sessionId;
      if (switched) return;
      deps.setSessionFilter("active");
      deps.dispatch({ type: "session.select", sessionId, title });
      if (canContinue) deps.setSheet(null);
    });
    if (!canContinue || connection !== client.initResult || !deps.ready()) {
      void attachmentDrafts.adopt(sessionId).catch(() => {});
      setActionFeedback(
        t("“{title}” was created, but the message was not sent. Go to that session, check the draft and send it.", {
          title,
        }),
      );
      if (deps.ready()) void deps.refreshSessionDirectory();
      return false;
    }
    void deps.refreshSessionDirectory();
    if (!message.hasStagedFiles) return true;
    try {
      message.attachmentIds.push(...(await attachmentDrafts.adopt(sessionId)));
      return true;
    } catch {
      setActionFeedback(
        t(
          "“{title}” was created, but an attachment could not be uploaded, so the message was not sent. Press “Try again” at the attachment, then send.",
          { title },
        ),
      );
      return false;
    }
  };

  const deliver = async (attempt: PendingSend, owner: string | undefined, isRetry: boolean) => {
    const { draft, params } = attempt;
    const sid = params.session_id;
    const sameOwner = () => owner === deps.getDraftOwner();
    setActionFeedback("");
    sends.awaitRun(sid, attempt.afterSeq);
    composerDrafts.submitting(draft);
    try {
      await sendComposerDraft(client, params, () => sameOwner() && deps.onConfirmed(draft), attempt.commandId, {
        onWaiting: () =>
          sameOwner() && setActionFeedback(t("A new version is starting. The message is sent afterwards")),
      });
      if (!sameOwner()) return;
      sends.forgetUnconfirmed(sid);
      setActionFeedback((now) => (now === SLOW_SEND_HINT || now === checks.blockedSendMessage("sending") ? "" : now));
    } catch (err) {
      if (!sameOwner()) return;
      sends.stopAwaiting(sid);
      const refused = err instanceof RpcError;
      if (err instanceof RpcUnconfirmedError || isTransientDisconnectError(err) || (isRetry && !refused)) {
        sends.keepUnconfirmed(sid, attempt);
        return;
      }
      sends.forgetUnconfirmed(sid);
      composerDrafts.notSent(draft);
      if (!(refused && err.isCapabilityUnsupported))
        deps.dispatch({ type: "notice.push", message: refused ? `${err.method}: ${err.message}` : String(err) });
      setActionFeedback(
        isRetry
          ? t("It is not known whether the last message arrived. See the error")
          : t("Not sent. See the error and try again"),
      );
    }
  };

  const handleSendTurn = async (e: Event) => {
    e.preventDefault();
    const retry = sends.currentUnconfirmedSend();
    const why = refusal(retry);
    if (why) {
      setActionFeedback(why);
      return;
    }
    const opened = activeSession();
    const attachments = attachmentDrafts.items();
    const message: Outgoing = {
      session: opened?.session_id ?? "",
      draft:
        retry?.draft ??
        composerDrafts.capture(
          opened?.session_id,
          attachments.map((a) => a.key),
        ),
      attachmentIds: attachments.flatMap((a) => (a.uploaded ? [a.uploaded.id] : [])),
      hasStagedFiles: attachments.some((a) => a.status === "staged"),
      delivery: deps.delivery(),
      owner: deps.getDraftOwner(),
      connection: client.initResult!,
    };
    sends.begin(message.session);
    const slow = setTimeout(() => {
      if (sends.isSessionSending(message.session) && (draftSession() ?? "") === message.session)
        setActionFeedback(SLOW_SEND_HINT);
    }, SLOW_SEND_MS);
    try {
      if (!opened && !(await openFirstSession(message))) return;
      const { session, draft } = message;
      const attempt = retry ?? {
        draft,
        deviceId: message.connection.device.id,
        commandId: randomUuid(),
        afterSeq: opened?.lastSeq ?? deps.sessionRevisions.next(session, state().sessions[session]?.lastSeq ?? "0"),
        params: {
          session_id: session,
          text: draft.text,
          attachments: message.attachmentIds,
          delivery: message.delivery,
        },
      };
      await deliver(attempt, message.owner, !!retry);
    } finally {
      clearTimeout(slow);
      sends.end(message.session);
    }
  };

  return { handleSendTurn };
}
