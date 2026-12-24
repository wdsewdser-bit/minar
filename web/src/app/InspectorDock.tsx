import { createEffect, createMemo, on, onCleanup, Show } from "solid-js";
import { AutomationsTab } from "../features/automations/AutomationList.tsx";
import { LedgerPanel } from "../Ledger.tsx";
import { thinkingLabel } from "../ModelChoice.tsx";
import { inspectorOpenPref, inspectorTabPref } from "../prefs.ts";
import { type ListMemory, SubagentDetail, SubagentList, TeamCards } from "../SubagentPanel.tsx";
import { effectiveHandoffPercent } from "../settingsCore.ts";
import { boardChanged } from "../subagentCore.ts";
import { WorkbenchInspector } from "../WorkbenchInspector.tsx";
import { useApp } from "./context.ts";

/** The ledger with the team board, which is read again when an event says it changed. */
function LedgerView() {
  const {
    activeEvents,
    activeSession,
    activeSessionId,
    can,
    client,
    inspectorData,
    ledgerOpen,
    pinUnsupported,
    ready,
    refreshTower,
    sessionCrud,
    state,
    subagents,
    tower,
    towerBusy,
  } = useApp();
  const boardRevision = createMemo(() => {
    const events = activeEvents();
    for (let i = events.length - 1; i >= 0; i--) if (boardChanged(events[i].type)) return events[i].seq;
  });
  createEffect(
    on([activeSessionId, ready, boardRevision], ([sid, connected]) => {
      if (!sid || !connected) return;
      let current = true;
      onCleanup(() => {
        current = false;
      });
      void client
        .call("session.subagents", {
          session_id: sid,
          limit: 200,
          include_team_board: true,
        })
        .then(({ team_board }) => {
          if (current && ledgerOpen() && state().activeSessionId === sid)
            subagents.setTeamBoards((prev) => ({ ...prev, [sid]: team_board }));
        })
        .catch(() => {});
    }),
  );
  return (
    <LedgerPanel
      session={activeSession()}
      tower={tower()}
      towerBusy={towerBusy()}
      pinUnsupported={pinUnsupported()}
      readEvidence={
        ready() && can("ledger.evidence", "read") ? (address) => client.call("ledger.evidence", address) : undefined
      }
      noteActions={inspectorData.ledgerNoteActions()}
      onRefreshTower={() => void refreshTower()}
      onTogglePin={(kind, id, pinned) => void sessionCrud.handleTogglePin(kind, id, pinned)}
    />
  );
}

/** The inspector beside the chat, joined to the open session. */
export function InspectorDock() {
  const {
    activeEvents,
    activeSession,
    automations,
    bootstrap,
    can,
    closeInspector,
    currentWindow,
    docked,
    inspectorData,
    isUnsupported,
    lastRunUsage,
    ledgerCount,
    liveActiveTurnUsage,
    loadChildMessageContent,
    loadChildToolContent,
    openInspectorTab,
    openSettings,
    openSubagent,
    pendingPermissions,
    ready,
    recheckProvider,
    resetRevertReview,
    running,
    sessionCrud,
    setActionFeedback,
    setRevertMode,
    setRevertProblem,
    setRevertTarget,
    shortModel,
    showApprovals,
    state,
    subagents,
    usage,
  } = useApp();
  const listMemory: ListMemory = { sessionId: "", scrollTop: 0 };
  const handoffPercent = createMemo(() => {
    const provider = bootstrap.providers().find((p) => p.provider_id === sessionCrud.currentTarget().provider_id);
    const { handoff_soft_remind_percent: soft, handoff_force_percent: force } = state().features;
    return effectiveHandoffPercent(
      soft ?? null,
      force ?? null,
      provider?.kind === "claude-bridge" || provider?.kind === "claude",
    );
  });

  const openLatestRevertPreview = () => {
    const s = activeSession();
    if (!s) return;
    const users = s.messages.filter((m) => m.role === "user");
    const lastUser = users.at(-1);
    if (!lastUser) {
      setActionFeedback("当前会话暂无可回退的用户回合");
      return;
    }
    resetRevertReview();
    setRevertMode("both");
    setRevertProblem("");
    setRevertTarget({
      sessionId: s.session_id,
      messageId: lastUser.message_id,
      turn: users.length,
      text: lastUser.text,
    });
  };
  const shownAgent = () => {
    const shown = subagents.childView()?.id;
    return shown ? subagents.activeSubagents().find((child) => child.child_id === shown) : undefined;
  };
  const panelBoard = () => subagents.teamBoards()[state().activeSessionId ?? ""];
  const teamCount = () => panelBoard()?.cards.length ?? 0;
  return (
    <WorkbenchInspector
      open={inspectorOpenPref()}
      docked={docked()}
      tab={inspectorTabPref()}
      onTab={(tab) => openInspectorTab(tab)}
      onClose={closeInspector}
      approvals={pendingPermissions().length}
      onApprovals={showApprovals}
      ready={ready()}
      session={activeSession()}
      diffFiles={inspectorData.diffFiles()}
      onOpenRevertPreview={
        activeSession()?.messages.some((m) => m.role === "user") ? openLatestRevertPreview : undefined
      }
      revertPreviewAvailable={!isUnsupported("session.revert.preview")}
      contextUsage={usage.contextUsage() ?? null}
      currentWindow={currentWindow()}
      lastRunUsage={lastRunUsage()}
      isLiveRunUsage={!!liveActiveTurnUsage()}
      sessionUsage={usage.sessionUsage()}
      cacheState={usage.promptCacheState()}
      cacheKeepalive={usage.cacheKeepalive()}
      turnRunning={running()}
      activeModelLabel={
        sessionCrud.currentTarget().model_id
          ? `${shortModel(sessionCrud.currentTarget().model_id)} · ${thinkingLabel(sessionCrud.currentTarget().default_thinking)}`
          : undefined
      }
      handoffUrgePercent={handoffPercent().urge}
      handoffForcePercent={handoffPercent().force}
      systemHealth={usage.systemHealth()}
      jobs={inspectorData.jobs()}
      daemons={inspectorData.daemons()}
      daemonLogs={inspectorData.daemonLogs()}
      onCloseDaemonLogs={() => inspectorData.setDaemonLogs(null)}
      jobsLoading={inspectorData.jobsLoading()}
      jobsError={inspectorData.jobsError()}
      onRefreshJobs={() => {
        void inspectorData.refreshJobsAndDaemons();
        void subagents.loadSubagentList();
      }}
      canCancelJob={can("job.cancel")}
      onCancelJob={(id) => void inspectorData.cancelJob(id)}
      canControlDaemon={can("daemon.control")}
      onControlDaemon={(dm, act) => void inspectorData.controlDaemon(dm, act)}
      subagentCount={subagents.subagentCount()}
      runningSubagents={subagents.runningSubagents()}
      showingAgentDetail={!!subagents.childView()}
      agentDetailTitle={shownAgent()?.name || "子代理"}
      onBackFromAgentDetail={subagents.closeChildSession}
      subagentView={
        <Show
          when={subagents.childView()?.id}
          keyed
          fallback={
            <Show when={state().activeSessionId} keyed>
              {(sid) => (
                <>
                  <Show when={teamCount() > 0}>
                    <TeamCards board={panelBoard()} sessionId={sid as string} />
                  </Show>
                  <SubagentList
                    sessionId={sid as string}
                    items={subagents.activeSubagents()}
                    board={panelBoard()}
                    events={activeEvents()}
                    loading={subagents.subagentListLoading()}
                    error={subagents.subagentListErrors()[sid as string]}
                    serverTotal={subagents.serverSubagentTotal()}
                    onRetry={ready() ? subagents.loadSubagentList : undefined}
                    now={subagents.subagentListNow()}
                    doneOpen={subagents.subagentDoneOpen()}
                    onDoneToggle={subagents.setSubagentDoneOpen}
                    onOpen={(item) => openSubagent(item.child_id)}
                    memory={listMemory}
                  />
                </>
              )}
            </Show>
          }
        >
          {(id) => (
            <SubagentDetail
              view={subagents.childView()!}
              item={shownAgent()}
              tab={subagents.childTab()}
              now={subagents.subagentListNow()}
              onTab={subagents.switchChildTab}
              onScroll={subagents.childScrolled}
              showLatest={subagents.childHasNew()}
              onLatest={subagents.scrollChildBottom}
              onShowAll={subagents.closeChildSession}
              readTool={loadChildToolContent}
              readMessage={loadChildMessageContent}
              footer={(isRunningChild) => (
                <>
                  <Show
                    when={isRunningChild && subagents.childView()?.parentId && !isUnsupported("session.subagent_stop")}
                  >
                    <button
                      type="button"
                      class="btn-danger-ghost btn-sm"
                      disabled={!ready() || subagents.stoppingChild() === id}
                      onClick={() => void subagents.stopChildSession(subagents.childView()!.parentId!, id as string)}
                    >
                      停止子代理
                    </button>
                  </Show>
                  <button
                    type="button"
                    class="btn-secondary btn-sm"
                    disabled={subagents.childView()?.loading}
                    onClick={() => void subagents.openChildSession(id as string, subagents.childView()?.parentId)}
                  >
                    刷新
                  </button>
                </>
              )}
            />
          )}
        </Show>
      }
      ledgerCount={ledgerCount()}
      canUpdateLedger={can("ledger.update")}
      onAddLedgerNote={(kind, content, pin) => inspectorData.addLedgerNote(kind, content, pin)}
      ledgerView={<LedgerView />}
      autoCount={automations.enabledCount()}
      automationsView={
        <AutomationsTab
          tasks={automations}
          workspaceRoot={activeSession()?.workspacePath}
          providers={bootstrap.providers()}
          pool={state().availableModels}
          onConfigureProviders={() => openSettings("providers")}
          onRecheckProvider={recheckProvider}
          onOpenSettings={() => openSettings("decision")}
        />
      }
      busyAction={inspectorData.busyAction()}
    />
  );
}
