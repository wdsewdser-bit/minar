import { createEffect, createMemo, type JSX, on, onCleanup, Show } from "solid-js";
import { Dynamic } from "solid-js/web";
import { AutomationsTab } from "../features/automations/AutomationsTab.tsx";
import { ContextTab } from "../features/inspector/ContextTab.tsx";
import { DiffTab } from "../features/inspector/DiffTab.tsx";
import { JobsTab } from "../features/inspector/JobsTab.tsx";
import { LedgerTab } from "../features/inspector/LedgerTab.tsx";
import type { WorkbenchTab } from "../features/inspector/types.ts";
import { LedgerPanel } from "../features/ledger/LedgerPanel.tsx";
import { thinkingLabel } from "../features/models/modelLabels.ts";
import { SubagentDetail } from "../features/subagents/SubagentDetail.tsx";
import { SubagentList } from "../features/subagents/SubagentList.tsx";
import { boardChanged } from "../features/subagents/subagentPoll.ts";
import { TeamCards } from "../features/subagents/TeamCards.tsx";
import { t } from "../i18n/translate.ts";
import { inspectorTabPref } from "../lib/prefs.ts";
import { effectiveHandoffPercent } from "../state/features.ts";
import { useApp } from "./context.ts";

function DiffView() {
  const { activeSession, inspectorData, isUnsupported, revert, setActionFeedback } = useApp();
  const openLatestRevertPreview = () => {
    const s = activeSession();
    if (!s) return;
    const users = s.messages.filter((m) => m.role === "user");
    const lastUser = users.at(-1);
    if (!lastUser) {
      setActionFeedback(t("This session has no turn to go back to"));
      return;
    }
    revert.open(
      { sessionId: s.session_id, messageId: lastUser.message_id, turn: users.length, text: lastUser.text },
      "both",
    );
  };
  return (
    <DiffTab
      files={inspectorData.diffFiles()}
      active={inspectorData.activeDiffFile()}
      onSelect={inspectorData.selectDiffFile}
      session={activeSession()}
      onOpenRevertPreview={
        activeSession()?.messages.some((m) => m.role === "user") ? openLatestRevertPreview : undefined
      }
      revertPreviewAvailable={!isUnsupported("session.revert.preview")}
    />
  );
}

function ContextView() {
  const {
    cacheState,
    activeSession,
    bootstrap,
    currentWindow,
    inspectorData,
    lastRunUsage,
    liveActiveTurnUsage,
    running,
    currentTarget,
    shortModel,
    state,
    systemHealth,
    usage,
  } = useApp();
  const handoffPercent = createMemo(() => {
    const provider = bootstrap.providers().find((p) => p.provider_id === currentTarget().provider_id);
    const { handoff_soft_remind_percent: soft, handoff_force_percent: force } = state().features;
    return effectiveHandoffPercent(
      soft ?? null,
      force ?? null,
      provider?.kind === "claude-bridge" || provider?.kind === "claude",
    );
  });
  const modelLabel = () => {
    const { model_id, default_thinking } = currentTarget();
    return model_id ? `${shortModel(model_id)} · ${thinkingLabel(default_thinking)}` : undefined;
  };
  return (
    <ContextTab
      session={activeSession()}
      changedFiles={inspectorData.diffFiles().length}
      contextUsage={usage.contextUsage() ?? null}
      currentWindow={currentWindow()}
      lastRunUsage={lastRunUsage()}
      isLiveRunUsage={!!liveActiveTurnUsage()}
      sessionUsage={usage.sessionUsage()}
      lifetimeUsage={usage.lifetimeUsage()}
      lifetimeLoading={usage.lifetimeLoading()}
      refreshLifetime={usage.refreshLifetime}
      cacheState={cacheState()}
      cacheKeepalive={usage.cacheKeepalive()}
      turnRunning={running()}
      activeModelLabel={modelLabel()}
      handoffUrgePercent={handoffPercent().urge}
      handoffForcePercent={handoffPercent().force}
      systemHealth={systemHealth()}
    />
  );
}

function JobsView() {
  const { can, inspectorData, ready, subagents } = useApp();
  return (
    <JobsTab
      ready={ready()}
      jobs={inspectorData.jobs()}
      daemons={inspectorData.daemons()}
      daemonLogs={inspectorData.daemonLogs()}
      onCloseDaemonLogs={() => inspectorData.setDaemonLogs(null)}
      loading={inspectorData.jobsLoading()}
      error={inspectorData.jobsError()}
      onRefresh={() => {
        void inspectorData.refreshJobsAndDaemons();
        void subagents.loadSubagentList();
      }}
      onCancelJob={can("job.cancel") ? (id) => void inspectorData.cancelJob(id) : undefined}
      onControlDaemon={
        can("daemon.control") ? (daemon, action) => void inspectorData.controlDaemon(daemon, action) : undefined
      }
      busyAction={inspectorData.busyAction()}
    />
  );
}

function AgentList() {
  const { activeEvents, openSubagent, ready, state, subagents } = useApp();
  const panelBoard = () => subagents.teamBoards()[state().activeSessionId ?? ""];
  const teamCount = () => panelBoard()?.cards.length ?? 0;
  return (
    <>
      <div class="sec-head">
        <span>{t("Subagents and teams")}</span>
        <span class="mono">{subagents.subagentCount()}</span>
      </div>
      <div class="insp-subagents-host">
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
                memory={subagents.listMemory}
              />
            </>
          )}
        </Show>
      </div>
    </>
  );
}

function AgentsView() {
  const { isUnsupported, loadChildMessageContent, loadChildToolContent, ready, subagents } = useApp();
  const shownAgent = () => {
    const shown = subagents.childView()?.id;
    return shown ? subagents.activeSubagents().find((child) => child.child_id === shown) : undefined;
  };
  return (
    <Show when={subagents.childView()?.id} keyed fallback={<AgentList />}>
      {(id) => (
        <div class="insp-agent-detail">
          <div class="sec-head">
            <button type="button" class="usage-link" onClick={subagents.closeChildSession}>
              {t("← Back to the subagents")}
            </button>
            <span class="truncate" style={{ "font-weight": 600 }}>
              {shownAgent()?.name || t("Subagents")}
            </span>
          </div>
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
                    {t("Stop the subagent")}
                  </button>
                </Show>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={subagents.childView()?.loading}
                  onClick={() => void subagents.openChildSession(id as string, subagents.childView()?.parentId)}
                >
                  {t("Refresh")}
                </button>
              </>
            )}
          />
        </div>
      )}
    </Show>
  );
}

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
    sessionActions,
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
    <LedgerTab
      draft={inspectorData.noteDraft()}
      onDraft={inspectorData.changeNoteDraft}
      onSave={can("ledger.update") ? () => void inspectorData.saveNoteDraft() : undefined}
      saving={inspectorData.busyAction() === "ledger:add"}
    >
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
        onTogglePin={(kind, id, pinned) => void sessionActions.togglePin(kind, id, pinned)}
      />
    </LedgerTab>
  );
}

function AutomationsView() {
  const { activeSession, automations, bootstrap, openSettings, recheckProvider, state } = useApp();
  return (
    <AutomationsTab
      tasks={automations}
      workspaceRoot={activeSession()?.workspacePath}
      providers={bootstrap.providers()}
      pool={state().availableModels}
      onConfigureProviders={() => openSettings("providers")}
      onRecheckProvider={recheckProvider}
      onOpenSettings={() => openSettings("decision")}
    />
  );
}

const VIEWS: Record<WorkbenchTab, () => JSX.Element> = {
  diff: DiffView,
  context: ContextView,
  jobs: JobsView,
  agents: AgentsView,
  ledger: LedgerView,
  auto: AutomationsView,
};

/** What the open tab shows. A file of its own: the page opens without it. */
export function InspectorContent() {
  return <Dynamic component={VIEWS[inspectorTabPref()]} />;
}
