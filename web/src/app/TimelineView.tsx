import { For, Show } from "solid-js";
import { Select } from "../components/Select.tsx";
import { providerAvailability } from "../features/providers/providerStatus.ts";
import { idleBackgroundNote } from "../features/runs/runStatus.ts";
import { MessageList } from "../features/timeline/MessageList.tsx";
import { ChildSessionOpener, SubagentLive, ToolContentReader } from "../features/timeline/toolContext.ts";
import { stateLabel } from "../lib/labels.ts";
import { workspaceOptionLabel } from "../state/selectors.ts";
import { useApp } from "./context.ts";

/** The history of the open session, or the start page without one. */
export function TimelineView() {
  const {
    activeArchived,
    activeSession,
    authSession,
    bootstrap,
    canReadReceipt,
    cancelQueuedInput,
    client,
    closeFind,
    composer,
    finding,
    isUnsupported,
    liveBlockList,
    loadMessageContent,
    loadToolContent,
    openReceipt,
    openSettings,
    openSubagent,
    queueWithdrawalEnabled,
    ready,
    resetRevertReview,
    running,
    runningBackgroundJobs,
    safeRpc,
    sessionCrud,
    setActionFeedback,
    setRevertMode,
    setRevertProblem,
    setRevertTarget,
    setTimelineContainer,
    setTimelineContent,
    state,
    subagents,
    usage,
    waiting,
  } = useApp();
  return (
    <div class="messages-scroll" ref={setTimelineContainer}>
      <div class="timeline-content col" ref={setTimelineContent}>
        <Show when={activeSession()?.historyBeforeSeq}>
          <button
            type="button"
            class="btn-secondary"
            disabled={!ready() || bootstrap.olderLoading()}
            onClick={() => void bootstrap.loadOlderHistory()}
          >
            {bootstrap.olderLoading() ? "正在加载更早的回合…" : "加载更早的回合"}
          </button>
        </Show>
        <ToolContentReader.Provider value={loadToolContent}>
          <ChildSessionOpener.Provider value={openSubagent}>
            <SubagentLive.Provider value={subagents.subagentLive}>
              <MessageList
                finding={finding()}
                onCloseFind={closeFind}
                session={activeSession()}
                home={
                  <div class="home">
                    <p class="home-title">今天做点什么？</p>
                    <p class="muted">选好工作目录，直接在下面说要做的事，发送后自动新建会话。</p>
                    <div class="home-row">
                      <Select
                        ariaLabel="工作目录"
                        width={360}
                        value={sessionCrud.homeWorkspace()}
                        onChange={sessionCrud.setHomeWorkspacePick}
                        options={state().workspaces.map((ws) => ({
                          value: ws.workspace_id,
                          label: workspaceOptionLabel(ws),
                        }))}
                      />
                      <button
                        type="button"
                        class="btn-ghost btn-sm"
                        disabled={!ready() || sessionCrud.creating() || isUnsupported("session.create")}
                        onClick={sessionCrud.openCreateModal}
                      >
                        填标题或其他目录…
                      </button>
                    </div>
                  </div>
                }
                turnQuotaReadings={usage.turnQuotaBySession()[activeSession()?.session_id ?? ""]}
                showTurnQuota={
                  state().features.enable_turn_quota !== false && activeSession()?.turnQuotaEnabled !== false
                }
                live={liveBlockList()}
                loading={bootstrap.historyLoading()}
                noProvider={
                  ready() &&
                  bootstrap.catalogState() === "loaded" &&
                  !bootstrap.providers().some((p) => ["checking", "unknown"].includes(providerAvailability(p))) &&
                  !state().tiers.some((t) => bootstrap.tierReady(t.tier))
                }
                waiting={waiting()}
                idleNote={idleBackgroundNote(running(), subagents.runningSubagents())}
                unsupported={isUnsupported}
                onConfigure={() => openSettings("providers")}
                onPin={(id, pinned) => void sessionCrud.handleTogglePin("message", id, pinned)}
                onFork={(msg) => void sessionCrud.handleForkSession(msg.seq, msg.seq ? `#${msg.seq}` : undefined)}
                onRevert={(msg, turn) => {
                  resetRevertReview();
                  setRevertMode("context_only");
                  setRevertProblem("");
                  setRevertTarget({
                    sessionId: msg.session_id,
                    messageId: msg.message_id,
                    turn,
                    text: msg.text,
                  });
                }}
                onLoadFull={(msg) => loadMessageContent(msg.session_id, msg.message_id)}
                onLoadReasoning={(msg) => loadMessageContent(msg.session_id, msg.message_id, "reasoning")}
                onShowReceipt={canReadReceipt() ? openReceipt : undefined}
                onSkipPrefetch={(sessionId, callId) =>
                  safeRpc(() => client.mutate("prefetch.skip", { session_id: sessionId, call_id: callId }))
                }
                onCancelInput={queueWithdrawalEnabled() ? cancelQueuedInput : undefined}
                onRestoreWithdrawn={composer.restoreWithdrawnDraft}
                onRestoreFailed={
                  !activeArchived() && !running() && !composer.currentUnconfirmedSend()
                    ? composer.restoreWithdrawnDraft
                    : undefined
                }
                onFeedback={setActionFeedback}
                onContinue={() => void composer.sendContinue()}
                continueBusy={composer.continuing() || composer.sending() || !ready()}
                offline={!!authSession() && !ready()}
              />
            </SubagentLive.Provider>
          </ChildSessionOpener.Provider>
        </ToolContentReader.Provider>
        <Show when={runningBackgroundJobs().length > 0}>
          <details class="fold" aria-label="后台作业">
            <summary>后台作业（{runningBackgroundJobs().length} 个正在运行）</summary>
            <ul>
              <For each={runningBackgroundJobs()}>
                {(job) => (
                  <li>
                    <strong>{String(job.command_summary ?? job.kind ?? "作业")}</strong> ·{" "}
                    {stateLabel(String(job.state))}
                    <code> {String(job.job_id)}</code>
                    <Show when={typeof job.output_summary === "string" && job.output_summary}>
                      <pre>{String(job.output_summary)}</pre>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </details>
        </Show>
      </div>
    </div>
  );
}
