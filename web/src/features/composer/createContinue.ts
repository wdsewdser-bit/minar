import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { explainError } from "../../lib/errors.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcUnconfirmedError } from "../../rpc/codec.ts";
import { isTransientDisconnectError, sendComposerDraft } from "../../rpc/turn.ts";
import type { SessionRevisions } from "../../state/revisions.ts";
import type { SessionView } from "../../types.ts";
import { CONTINUE_TEXT } from "../runs/truncation.ts";
import type { SendChecks } from "./createSendChecks.ts";
import type { PendingSend, SendState } from "./createSendState.ts";

export interface ContinueDeps {
  client: HarnessRpcClient;
  ready: () => boolean;
  running: () => boolean;
  activeSession: () => SessionView | null;
  isUnsupported: (method: string) => boolean;
  sessionRevisions: SessionRevisions;
  setActionFeedback: (message: string) => void;
  getDraftOwner: () => string | undefined;
}

/** The button “Continue” asks the model to go on. What is in the field stays there. */
export function createContinue(deps: ContinueDeps & { sends: SendState; checks: SendChecks }) {
  const { client, sends, checks, setActionFeedback } = deps;
  const [continuing, setContinuing] = createSignal(false);

  const sendContinue = async () => {
    const s = deps.activeSession();
    if (!s || continuing() || deps.running() || sends.sending() || s.archived || sends.currentUnconfirmedSend()) return;
    if (!deps.ready() || deps.isUnsupported("turn.send")) {
      setActionFeedback(checks.blockedSendMessage(!deps.ready() ? "disconnected" : "unsupported"));
      return;
    }
    const sid = s.session_id;
    const owner = deps.getDraftOwner();
    const attempt: PendingSend = {
      // Version 0 matches no draft, so confirming it never clears what the user is typing.
      draft: { session: sid, text: CONTINUE_TEXT, version: 0, attachmentKeys: [] },
      deviceId: client.initResult?.device.id ?? "",
      commandId: randomUuid(),
      afterSeq: s.lastSeq ?? deps.sessionRevisions.next(sid, "0"),
      params: { session_id: sid, text: CONTINUE_TEXT, attachments: [], delivery: "queue" },
    };
    setContinuing(true);
    sends.begin(sid);
    try {
      await sendComposerDraft(client, attempt.params, () => {}, attempt.commandId);
    } catch (err) {
      if (owner !== deps.getDraftOwner()) return;
      if (err instanceof RpcUnconfirmedError || isTransientDisconnectError(err)) sends.keepUnconfirmed(sid, attempt);
      else setActionFeedback(t("“Continue” was not sent: {error}", { error: explainError(err) }));
    } finally {
      sends.end(sid);
      setContinuing(false);
    }
  };

  return { continuing, sendContinue };
}
