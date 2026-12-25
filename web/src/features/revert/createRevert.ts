import { createMemo, createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { explainError } from "../../lib/errors.ts";
import { compareSeq } from "../../lib/seq.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError } from "../../rpc/codec.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type { AppState, DurableEvent, RevertMode, SessionView } from "../../types.ts";
import { revertOutcome, undoableRevert } from "./revertFlow.ts";
import { type ReviewedRevert, readRevertPreview, revertReviewedParams } from "./revertPreview.ts";

/** The user message before which the session shall end again. */
export interface RevertTarget {
  sessionId: string;
  messageId: string;
  turn: number;
  text: string;
}

export type Revert = ReturnType<typeof createRevert>;

/** The server's plan of a revert. An answer that comes after the choice changed is dropped. */
function createReview(client: HarnessRpcClient, setProblem: (problem: string) => void) {
  const [reviewed, setReviewed] = createSignal<ReviewedRevert>();
  const [reading, setReading] = createSignal(false);
  let generation = 0;
  const reset = () => {
    generation++;
    setReading(false);
    setReviewed(undefined);
  };
  const read = async ({ sessionId, messageId }: RevertTarget, mode: RevertMode) => {
    reset();
    const own = generation;
    const connection = client.initResult;
    setReading(true);
    setProblem("");
    try {
      const raw = await client.call("session.revert.preview", {
        session_id: sessionId,
        before_message_id: messageId,
        mode,
      });
      if (own !== generation || connection !== client.initResult) return;
      const plan = readRevertPreview(raw, mode);
      if (plan) setReviewed({ sessionId, messageId, plan });
      else setProblem(t("The preview is not complete. Preview again."));
    } catch (err) {
      if (own === generation) setProblem(explainError(err));
    } finally {
      if (own === generation) setReading(false);
    }
  };
  return { reviewed, reading, read, reset };
}

/** Takes a session back to before one of its messages: the choice, its preview, the revert itself and its undo. */
export function createRevert({
  client,
  safeRpc,
  state,
  dispatch,
  scopes,
  activeSession,
  activeSessionId,
  activeArchived,
  activeRunId,
  activeEvents,
  ready,
  running,
  isUnsupported,
  fullMessageText,
  composerText,
  setComposerText,
  setActionFeedback,
}: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  scopes: () => readonly string[];
  activeSession: () => SessionView | null;
  activeSessionId: () => string | null;
  activeArchived: () => boolean;
  activeRunId: () => string | null;
  activeEvents: () => DurableEvent[];
  ready: () => boolean;
  running: () => boolean;
  isUnsupported: (method: string) => boolean;
  fullMessageText: (sessionId: string, messageId: string) => Promise<string | undefined>;
  composerText: () => string;
  setComposerText: (text: string) => void;
  setActionFeedback: (message: string) => void;
}) {
  const [target, setTarget] = createSignal<RevertTarget | null>(null);
  const [mode, setMode] = createSignal<RevertMode>("context_only");
  const [reverting, setReverting] = createSignal(false);
  const [problem, setProblem] = createSignal("");
  const review = createReview(client, setProblem);
  /** What a revert put back into the message field. */
  let refilled: { sessionId: string; text: string } | undefined;

  const supported = () => !isUnsupported("session.revert");
  const previewSupported = () => !isUnsupported("session.revert.preview");
  /** The server checks the scope again; the page only says it earlier. */
  const allowed = (wanted: RevertMode) => wanted === "context_only" || scopes().includes("exec");
  const idle = () => ready() && !running() && !reverting() && !review.reading();

  const choose = (next: RevertMode) => {
    review.reset();
    setProblem("");
    setMode(next);
  };
  const open = (next: RevertTarget, initial: RevertMode) => {
    choose(initial);
    setTarget(next);
  };
  const close = () => {
    review.reset();
    setTarget(null);
  };

  const canPreview = () =>
    previewSupported() && idle() && allowed(mode()) && !!target() && target()?.sessionId === activeSessionId();
  const preview = async () => {
    const to = target();
    if (to && canPreview()) await review.read(to, mode());
  };
  /** The session went on after the plan was made. */
  const outdated = () =>
    target()?.sessionId !== activeSessionId() ||
    compareSeq(activeSession()?.lastSeq, review.reviewed()?.plan.expected_seq) > 0;

  /** The request for what was chosen and reviewed, undefined when it needs a (new) preview. */
  const request = () => {
    const to = target();
    const session = activeSession();
    if (!to || !session || session.session_id !== to.sessionId) return;
    return revertReviewedParams(
      review.reviewed(),
      to.sessionId,
      to.messageId,
      mode(),
      session.lastSeq,
      previewSupported(),
    );
  };
  const canConfirm = () => supported() && idle() && allowed(mode()) && !!request();
  const finish = (sessionId: string, outcome: ReturnType<typeof revertOutcome>, original?: string) => {
    const { complete, contextReverted, message } = outcome;
    setActionFeedback(complete ? message : "");
    if (complete || contextReverted) {
      setProblem("");
      close();
    } else setProblem(message);
    // The message is gone with the context, so the dialog could not say what is missing. A notice stays until it is read.
    if (contextReverted && !complete) dispatch({ type: "notice.push", message });
    // A draft is never overwritten.
    if (contextReverted && original && state().activeSessionId === sessionId && !composerText().trim()) {
      setComposerText(original);
      refilled = { sessionId, text: original };
    }
  };
  const confirm = async () => {
    const params = request();
    if (!params || !canConfirm()) return;
    const { session_id, before_message_id } = params;
    setReverting(true);
    try {
      // The revert folds the message away, so its text is read first.
      const original = params.mode === "files_only" ? undefined : await fullMessageText(session_id, before_message_id);
      const reply = await safeRpc(async () => {
        try {
          return await client.mutate("session.revert", params);
        } catch (err) {
          if (
            err instanceof RpcError &&
            previewSupported() &&
            /REVISION_CONFLICT|REVERT_PREVIEW_(STALE|BLOCKED)/.test(err.message + " " + err.codeName)
          ) {
            review.reset();
            setProblem(t("What goes back has changed. Preview again."));
          }
          throw err;
        }
      });
      if (reply.ok) finish(session_id, revertOutcome(params.mode, reply.value), original);
    } finally {
      setReverting(false);
    }
  };

  const canUndo = createMemo(
    () => !!activeSessionId() && !activeArchived() && !activeRunId() && undoableRevert(activeEvents()),
  );
  const undo = async () => {
    const session = activeSession();
    if (!session) return;
    const { session_id, lastSeq: expected_seq } = session;
    setReverting(true);
    try {
      const reply = await safeRpc(() =>
        client.mutate("session.revert", { session_id, expected_seq, mode: "context_only", undo: true }),
      );
      if (!reply.ok) return;
      setActionFeedback(t("Undone: the conversation is as it was before going back"));
      // The message is back in the session, so the copy in the field goes unless it was changed.
      if (refilled?.sessionId === session_id && composerText() === refilled.text) setComposerText("");
      refilled = undefined;
    } finally {
      setReverting(false);
    }
  };

  return {
    target,
    mode,
    problem,
    reverting,
    running,
    reviewed: review.reviewed,
    reading: review.reading,
    supported,
    previewSupported,
    allowed,
    outdated,
    open,
    close,
    choose,
    canPreview,
    preview,
    canConfirm,
    confirm,
    canUndo,
    undo,
  };
}
