import { createMemo, createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { omitKey } from "../../lib/record.ts";
import type { ComposerSendParams } from "../../rpc/turn.ts";
import type { AppState, DurableEvent } from "../../types.ts";
import type { SentMark } from "../runs/runStatus.ts";
import type { SubmittedDraft } from "./composerDrafts.ts";
import { acquireSendSlot, isSendSlotActive, reconcilePendingSends, releaseSendSlot } from "./pendingSends.ts";

export type PendingSend = {
  draft: SubmittedDraft;
  params: ComposerSendParams;
  /** The last event known when the message left; a later one answers it. */
  afterSeq: string;
  commandId: string;
  deviceId: string;
};

export const UNCONFIRMED_SEND_HINT = t(
  "It is not known whether the message arrived. Ask again when the connection is back. The draft stays",
);

/** The messages on their way to the server. Each session has its own, so one that waits holds up no other session. */
export function createSendState(deps: {
  state: () => AppState;
  /** The session that the field writes to. None on the home page. */
  draftSession: () => string | undefined;
  /** The server has this message. */
  onConfirmed: (draft: SubmittedDraft) => void;
  actionFeedback: () => string;
  setActionFeedback: (message: string) => void;
}) {
  const { state, draftSession } = deps;
  const [sendingSessions, setSendingSessions] = createSignal<Record<string, number>>({});
  const [sendingSince, setSendingSince] = createSignal<Record<string, SentMark>>({});
  const [unconfirmedSends, setUnconfirmedSends] = createSignal(new Map<string, PendingSend>());

  const isSessionSending = (sid = draftSession()) => isSendSlotActive(sendingSessions(), sid);
  const sending = () => isSessionSending("") || isSessionSending();
  const currentUnconfirmedSend = createMemo(() => {
    const pending = unconfirmedSends().get(draftSession() ?? "");
    return pending?.deviceId === state().connection.device?.id ? pending : undefined;
  });
  const hasPendingSends = () => Object.keys(sendingSessions()).length > 0 || unconfirmedSends().size > 0;

  const forgetUnconfirmed = (sid: string) =>
    setUnconfirmedSends((sends) => (sends.has(sid) ? new Map([...sends].filter(([id]) => id !== sid)) : sends));

  const reconcileUnconfirmedSends = (events: readonly DurableEvent[]) => {
    const { remaining, confirmed } = reconcilePendingSends(unconfirmedSends(), events);
    if (confirmed.length === 0) return;
    setUnconfirmedSends(remaining);
    for (const { sessionId, entry } of confirmed) {
      deps.onConfirmed(entry.draft);
      if ((draftSession() ?? "") === sessionId && deps.actionFeedback() === UNCONFIRMED_SEND_HINT)
        deps.setActionFeedback("");
    }
  };

  /** Nobody knows whether the message arrived: its command stays until an event names it or the user tries again. */
  const keepUnconfirmed = (sid: string, attempt: PendingSend) => {
    setUnconfirmedSends((sends) => new Map(sends).set(sid, attempt));
    reconcileUnconfirmedSends(state().sessions[sid]?.events ?? []);
    if (unconfirmedSends().has(sid)) deps.setActionFeedback(UNCONFIRMED_SEND_HINT);
  };

  return {
    isSessionSending,
    sending,
    sendingSince,
    currentUnconfirmedSend,
    hasPendingSends,
    forgetUnconfirmed,
    reconcileUnconfirmedSends,
    keepUnconfirmed,
    begin: (sid: string) => setSendingSessions((slots) => acquireSendSlot(slots, sid)),
    /** The first message of the home page got a session. */
    move: (from: string, to: string) =>
      setSendingSessions((slots) => acquireSendSlot(releaseSendSlot(slots, from), to)),
    end: (sid: string) => setSendingSessions((slots) => releaseSendSlot(slots, sid)),
    /** From now on the page shows that it waits for a run after `afterSeq`. */
    awaitRun: (sid: string, afterSeq: string) =>
      setSendingSince((marks) => ({ ...marks, [sid]: { atMs: Date.now(), afterSeq } })),
    stopAwaiting: (sid: string) => setSendingSince((marks) => omitKey(marks, sid)),
    reset: () => {
      setUnconfirmedSends(new Map());
      setSendingSince({});
    },
    forget: (sid: string) => {
      setSendingSince((marks) => omitKey(marks, sid));
      forgetUnconfirmed(sid);
    },
  };
}

export type SendState = ReturnType<typeof createSendState>;
