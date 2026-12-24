import { createMemo, createSignal, For, Show } from "solid-js";
import type { SafeRpc } from "./appRpc.ts";
import { confirmedRevert, type RevertReply, revertOutcome, undoableRevert } from "./interactionCore.ts";
import { explainError } from "./providerCore.ts";
import { RevertPreviewPanel } from "./RevertPreviewPanel.tsx";
import { type ReviewedRevert, readRevertPreview, revertReviewedParams } from "./revertPreviewCore.ts";
import { type HarnessRpcClient, RpcError } from "./rpc.tsx";
import type { StateAction } from "./stateCore.ts";
import type { AppState, AuthSessionInfo, DurableEvent, RevertMode, SessionView } from "./types.ts";
import { Dialog } from "./ui.tsx";

export function createRevert({
  client,
  safeRpc,
  state,
  dispatch,
  authSession,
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
  authSession: () => AuthSessionInfo | null;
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
  const [revertTarget, setRevertTarget] = createSignal<{
    sessionId: string;
    messageId: string;
    turn: number;
    text: string;
  } | null>(null);
  const [revertMode, setRevertMode] = createSignal<RevertMode>("context_only");
  const [reverting, setReverting] = createSignal(false);
  const [revertProblem, setRevertProblem] = createSignal("");
  const [revertReview, setRevertReview] = createSignal<ReviewedRevert>();
  const [readingRevertPreview, setReadingRevertPreview] = createSignal(false);
  let revertPreviewGeneration = 0;
  let refilled: { sessionId: string; text: string } | undefined;
  const canRestoreFiles = () => (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("exec");
  const hasRevertPreview = () => !isUnsupported("session.revert.preview");
  const resetRevertReview = () => {
    revertPreviewGeneration++;
    setReadingRevertPreview(false);
    setRevertReview(undefined);
  };
  const closeRevert = () => {
    resetRevertReview();
    setRevertTarget(null);
  };
  const previewRevert = async () => {
    const target = revertTarget();
    const mode = revertMode();
    if (
      !target ||
      target.sessionId !== activeSessionId() ||
      !hasRevertPreview() ||
      !ready() ||
      running() ||
      readingRevertPreview() ||
      (mode !== "context_only" && !canRestoreFiles())
    )
      return;
    resetRevertReview();
    const generation = revertPreviewGeneration;
    const connection = client.initResult;
    setReadingRevertPreview(true);
    setRevertProblem("");
    try {
      const raw = await client.call("session.revert.preview", {
        session_id: target.sessionId,
        before_message_id: target.messageId,
        mode,
      });
      if (generation !== revertPreviewGeneration || connection !== client.initResult) return;
      const plan = readRevertPreview(raw, mode);
      if (plan) setRevertReview({ sessionId: target.sessionId, messageId: target.messageId, plan });
      else setRevertProblem("回退预览不完整，请重新预览。");
    } catch (err) {
      if (generation === revertPreviewGeneration)
        setRevertProblem(explainError(err instanceof Error ? err.message : String(err)));
    } finally {
      if (generation === revertPreviewGeneration) setReadingRevertPreview(false);
    }
  };
  const confirmRevertParams = () => {
    const target = revertTarget(),
      sess = activeSession();
    if (!target || !sess || sess.session_id !== target.sessionId) return;
    return revertReviewedParams(
      revertReview(),
      sess.session_id,
      target.messageId,
      revertMode(),
      sess.lastSeq,
      hasRevertPreview(),
    );
  };
  /**
   * 回退到某条用户消息之前；对话框本身就是二次确认 / Revert to before a user message; the dialog is the confirmation.
   * 权限仍由服务端校验，界面只做提前说明 / The server still enforces permissions.
   */
  const handleRevert = async (mode: RevertMode, messageId: string) => {
    const s = activeSession();
    if (!s) return;
    if (mode !== "context_only" && !canRestoreFiles()) {
      dispatch({ type: "notice.push", message: "FILE_REVERT_EXEC_REQUIRED" });
      return;
    }
    if (!messageId) {
      setActionFeedback("没有可回退的内容");
      return;
    }
    const params = confirmRevertParams();
    if (!params || params.mode !== mode || params.before_message_id !== messageId) return;
    setReverting(true);
    try {
      await confirmedRevert(
        mode,
        "所选轮之前",
        () => true,
        async () => {
          // 回退后原消息会折叠，先取全文用于回填 / Read the full text before the message is folded away.
          const original = mode === "files_only" ? undefined : await fullMessageText(s.session_id, messageId);
          const res = await safeRpc(async () => {
            try {
              return await client.mutate<RevertReply>("session.revert", params);
            } catch (err) {
              if (
                err instanceof RpcError &&
                hasRevertPreview() &&
                /REVISION_CONFLICT|REVERT_PREVIEW_(STALE|BLOCKED)/.test(err.message + " " + err.codeName)
              ) {
                resetRevertReview();
                setRevertProblem("回退范围已变化，请重新预览。");
              }
              throw err;
            }
          });
          if (res.ok) {
            const outcome = revertOutcome(mode, res.value);
            if (outcome.complete) {
              setActionFeedback(outcome.message);
              setRevertProblem("");
              closeRevert();
            } else if (outcome.contextReverted) {
              // 上下文已回退，目标消息不在了，弹窗留着没用；原因用不会自动消失的提示说明。
              // The context is reverted and the target is gone, so the dialog closes; a notice that stays explains.
              setActionFeedback("");
              setRevertProblem("");
              closeRevert();
              dispatch({ type: "notice.push", message: outcome.message });
            } else {
              setActionFeedback("");
              setRevertProblem(outcome.message);
            }
            // 不覆盖已有草稿 / Never overwrite a draft.
            if (
              outcome.contextReverted &&
              original &&
              state().activeSessionId === s.session_id &&
              !composerText().trim()
            ) {
              setComposerText(original);
              refilled = { sessionId: s.session_id, text: original };
            }
          }
        },
      );
    } finally {
      setReverting(false);
    }
  };

  const canUndoRevert = createMemo(
    () => !!activeSessionId() && !activeArchived() && !activeRunId() && undoableRevert(activeEvents()),
  );
  const handleUndoRevert = async () => {
    const s = activeSession();
    if (!s) return;
    setReverting(true);
    try {
      const res = await safeRpc(() =>
        client.mutate("session.revert", {
          session_id: s.session_id,
          expected_seq: s.lastSeq,
          mode: "context_only",
          undo: true,
        }),
      );
      if (res.ok) {
        setActionFeedback("已撤销回退，对话恢复到回退前");
        // 回填内容未改动时一并清掉，避免重复发送 / Clear an untouched refill so it is not sent twice.
        if (refilled?.sessionId === s.session_id && composerText() === refilled.text) setComposerText("");
        refilled = undefined;
      }
    } finally {
      setReverting(false);
    }
  };

  const RevertDialog = () => (
    <Show when={revertTarget()}>
      {(target) => (
        <Dialog
          title={`回退到第 ${target().turn} 轮之前`}
          wide
          busy={reverting()}
          onClose={closeRevert}
          footer={
            <>
              <button type="button" class="btn-secondary" disabled={reverting()} onClick={closeRevert}>
                取消
              </button>
              <Show when={hasRevertPreview()}>
                <button
                  type="button"
                  class="btn-secondary"
                  disabled={
                    !ready() ||
                    reverting() ||
                    running() ||
                    readingRevertPreview() ||
                    target().sessionId !== activeSessionId() ||
                    (revertMode() !== "context_only" && !canRestoreFiles())
                  }
                  onClick={() => void previewRevert()}
                >
                  {readingRevertPreview() ? "预览中…" : revertReview() ? "重新预览" : "预览影响"}
                </button>
              </Show>
              <button
                type="button"
                class="btn-danger"
                disabled={
                  !ready() ||
                  reverting() ||
                  running() ||
                  readingRevertPreview() ||
                  isUnsupported("session.revert") ||
                  !confirmRevertParams() ||
                  (revertMode() !== "context_only" && !canRestoreFiles())
                }
                onClick={() => void handleRevert(revertMode(), target().messageId)}
              >
                {reverting() ? "回退中…" : "确认回退"}
              </button>
            </>
          }
        >
          <p class="row-d">目标：撤销这条消息及之后的回合。</p>
          <blockquote class="quote">
            {target().text.length > 160 ? target().text.slice(0, 160) + "…" : target().text}
          </blockquote>
          <Show when={revertReview()} keyed>
            {(review) => (
              <RevertPreviewPanel
                plan={review.plan}
                stale={
                  target().sessionId !== activeSessionId() ||
                  BigInt(activeSession()?.lastSeq ?? "0") > BigInt(review.plan.expected_seq)
                }
              />
            )}
          </Show>
          <Show when={revertProblem()}>
            <p class="inline-alert" role="alert">
              {revertProblem()}
            </p>
          </Show>
          <Show when={running()}>
            <p class="inline-alert">回合运行中，请先停止再回退。</p>
          </Show>
          <Show when={isUnsupported("session.revert")}>
            <p class="inline-alert">当前服务不支持回退。</p>
          </Show>
          <Show when={!canRestoreFiles()}>
            <p class="inline-alert">
              当前配对设备没有文件恢复（exec）权限，只能回退上下文。文件恢复需在电脑本机用管理员登录。
            </p>
          </Show>
          <div class="choice-list" role="radiogroup" aria-label="回退方式">
            <For
              each={
                [
                  ["context_only", "仅上下文", "撤回这条消息之后的对话上下文，不修改文件。发送下一条消息前可撤销。"],
                  ["files_only", "仅文件", "把文件恢复到这一轮之前的检查点，对话上下文不变。"],
                  ["both", "上下文和文件", "同时回退对话上下文和文件。"],
                ] as Array<[RevertMode, string, string]>
              }
            >
              {([mode, label, desc]) => {
                const blocked = () => mode !== "context_only" && !canRestoreFiles();
                return (
                  <label class={`choice${revertMode() === mode ? " on" : ""}${blocked() ? " disabled" : ""}`}>
                    <input
                      type="radio"
                      name="revert-mode"
                      value={mode}
                      checked={revertMode() === mode}
                      disabled={blocked()}
                      onChange={() => {
                        resetRevertReview();
                        setRevertProblem("");
                        setRevertMode(mode);
                      }}
                    />
                    <span>
                      <b>{label}</b>
                      <small>{blocked() ? "需要文件恢复权限" : desc}</small>
                    </span>
                  </label>
                );
              }}
            </For>
          </div>
        </Dialog>
      )}
    </Show>
  );

  return {
    reverting,
    setRevertTarget,
    setRevertMode,
    setRevertProblem,
    resetRevertReview,
    canUndoRevert,
    handleUndoRevert,
    RevertDialog,
  };
}
