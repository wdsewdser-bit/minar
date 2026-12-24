import { createEffect, createMemo, createSignal, For, type JSX, on, onCleanup, onMount, Show, untrack } from "solid-js";
import { CreateSessionDialog, DeleteSessionDialog, RenameSessionDialog } from "./AppDialogs.tsx";
import { ApprovalInbox } from "./ApprovalInbox.tsx";
import { AttachmentPicker } from "./AttachmentPicker.tsx";
import { createApprovalBadge } from "./appApproval.ts";
import { createContentReaders } from "./appContent.ts";
import { createInspectorData } from "./appInspectorData.ts";
import { createLedgerReader } from "./appLedger.ts";
import { createRevert } from "./appRevert.tsx";
import { createSafeRpc } from "./appRpc.ts";
import { approvalInboxAvailable, type InboxSession } from "./approvalInboxCore.ts";
import { evaluateAwayNotification, formatDocumentTitle, nextUnreadCount } from "./awayNotifyCore.ts";
import { claimBuildReload, createBuildVersionCheck, watchBuildVisibility, webCommit } from "./buildVersion.ts";
import { setChatImagePreviewOn } from "./ChatImagePreview.tsx";
import { CommandPalette } from "./CommandPalette.tsx";
import {
  ApprovalCards,
  Composer,
  ContextMeter,
  PermissionTag,
  policyLabel,
  QuotaExpiry,
  SessionControls,
} from "./Composer.tsx";
import { ComposerDrafts } from "./composerDraftCore.ts";
import { type DecisionSettings, makeDecisionWarmer } from "./decisionCore.ts";
import { FirstSession } from "./firstSessionCore.ts";
import { followTimeline, resetTimelineFollow } from "./followScroll.ts";
import { HistorySearchDialog } from "./HistorySearch.tsx";
import type { HistorySearchHit } from "./historySearchCore.ts";
import { useAuth } from "./hooks/useAuth.ts";
import { ROUTE_CHECKING_HINT, UNCONFIRMED_SEND_HINT, useComposerSubmit } from "./hooks/useComposerSubmit.ts";
import { useRpcBootstrap } from "./hooks/useRpcBootstrap.ts";
import { useSessionCrud } from "./hooks/useSessionCrud.ts";
import { useSubagentSync } from "./hooks/useSubagentSync.ts";
import { useUsagePolling } from "./hooks/useUsagePolling.ts";
import { canWithdrawInput, type InputWithdrawal, withdrawInput } from "./inputCancelCore.ts";
import { SessionRevisions } from "./interactionCore.ts";
import { createLazyPage, LazyPage } from "./LazyPage.tsx";
import { LedgerPanel } from "./Ledger.tsx";
import { MessageList, revealMessage } from "./Messages.tsx";
import { ModelThinkingPill, thinkingLabel } from "./ModelChoice.tsx";
import { withoutModalMarker } from "./modalHistory.ts";
import { hasActiveModal } from "./modalStack.ts";
import { PersistentCompanion } from "./PersistentCompanion.tsx";
import { isLanEntry, watchLoginFragments } from "./pairingCore.ts";
import { createPanelNav, type PanelStack, panelTab, panelTop } from "./panelNav.ts";
import {
  applyTheme,
  inspectorOpenPref,
  inspectorTabPref,
  notifyPref,
  setInspectorOpenPref,
  setInspectorTabPref,
  setSidebarCollapsed,
  setThemePref,
  sidebarCollapsed,
  zhOnly,
  zhReason,
} from "./prefs.ts";
import { displayTarget, explainError, modelLabel, providerAvailability, restoreThinking } from "./providerCore.ts";
import { QuotaBanners } from "./QuotaBanner.tsx";
import { quotaWarnings } from "./quotaWarning.ts";
import { RunReceiptDialog } from "./RunReceipt.tsx";
import {
  bootstrapSessionSubscription,
  directoryReplyIsCurrent,
  HarnessRpcClient,
  SESSION_DIRECTORY_LIMIT,
  type SessionDirectory,
} from "./rpc.tsx";
import { receiptAvailable } from "./runReceiptCore.ts";
import { formatElapsed, idleBackgroundNote, liveThinkingProgress, runActivity } from "./runStatusCore.ts";
import { SessionConstraintCard } from "./SessionConstraintCard.tsx";
import { GlobalActions, LogoutButton, SessionPanel } from "./Sidebar.tsx";
import { createDocked } from "./SidePanel.tsx";
import { SubagentButtons } from "./SubagentButton.tsx";
import { type ListMemory, SubagentDetail, SubagentList, TeamCards } from "./SubagentPanel.tsx";
import { constraintPatch } from "./sessionConstraintCore.ts";
import { SettingsNav, type SettingsSection } from "./settings/SettingsNav.tsx";
import { buildTierSetParams, effectiveHandoffPercent } from "./settingsCore.ts";
import {
  createAppStore,
  createLogMemo,
  isMethodUnsupported,
  latestLiveBlockSeq,
  needsPartBaseline,
  partitionSessions,
  runPhaseLabel,
  workspaceOptionLabel,
} from "./state.tsx";
import { backgroundJobsFromEvents } from "./stateCore.ts";
import { boardChanged, hasRunningSubagent, restartChildPollOnDispatch } from "./subagentCore.ts";
import { ChildSessionOpener, SubagentLive, ToolContentReader } from "./ToolActivity.tsx";
import { connectionLabel, QuotaDetails, QuotaIndicator, TitleButton } from "./TopBar.tsx";
import { getSessionTimelineProjection } from "./turnCore.ts";
import type {
  AuthSessionInfo,
  SessionView,
  TeamBoard,
  ThinkingLevel,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
  TurnUsageSummary,
} from "./types.ts";
import { Icon, Select, Sheet } from "./ui.tsx";
import type { SessionFilter } from "./uiCore.ts";
import { latestChatGptFast, selectExpiringQuotaWindow } from "./usageCore.ts";
import { randomUuid } from "./uuid.ts";
import { visibleClock, visibleTimer } from "./visibility.ts";
import { WorkbenchInspector } from "./WorkbenchInspector.tsx";
import type { CommandPaletteItem, WorkbenchTab } from "./workbenchTypes.ts";

export function SidebarFrame(props: {
  authSession: () => AuthSessionInfo | null;
  ready: () => boolean;
  children: import("solid-js").JSX.Element;
}) {
  const { authSession, ready } = props;
  return (
    <fieldset
      class="auth-controls"
      disabled={!authSession()}
      data-region="sidebar"
      data-offline={authSession() && !ready() ? "" : undefined}
      title={!authSession() ? "先配对或等待重新连接" : ""}
    >
      {props.children}
    </fieldset>
  );
}

export function App() {
  const { state, dispatch } = createAppStore();
  createEffect(() => setChatImagePreviewOn(state().features.enable_chat_image_preview !== false));

  const [view, setView] = createSignal<"chat" | "settings">("chat");
  const [settingsSection, setSettingsSection] = createSignal<SettingsSection>("features");
  const settingsPage = createLazyPage(() => import("./Settings.tsx"));
  const [settingsDirty, setSettingsDirty] = createSignal(false);
  const [cmdOpen, setCmdOpen] = createSignal(false);
  const [composerFocused, setComposerFocused] = createSignal(false);
  const [sheet, setSheet] = createSignal<null | "sessions" | "controls" | "quota">(null);
  const [sessionFilter, setSessionFilter] = createSignal<SessionFilter>("active");
  const [actionFeedback, setActionFeedback] = createSignal("");
  const [recoveryPaused, setRecoveryPaused] = createSignal(false);
  const [fileDragging, setFileDragging] = createSignal(false);
  const [timelineContainer, setTimelineContainer] = createSignal<HTMLDivElement>();
  const [timelineContent, setTimelineContent] = createSignal<HTMLDivElement>();

  createEffect(() => {
    const message = actionFeedback();
    if (!message) return;
    const timer = setTimeout(() => setActionFeedback((prev) => (prev === message ? "" : prev)), 8000);
    onCleanup(() => clearTimeout(timer));
  });

  const openSettings = (section: SettingsSection = settingsSection()) => {
    setSettingsSection(section);
    setView("settings");
    setSheet(null);
  };
  const leaveSettings = () => {
    if (settingsDirty() && !window.confirm("设置里有未保存的改动，离开会丢弃这些草稿。确定离开？")) return false;
    setSettingsDirty(false);
    setView("chat");
    return true;
  };

  const [buildMismatch, setBuildMismatch] = createSignal("");
  const [buildReloadTarget, setBuildReloadTarget] = createSignal<string>();
  const buildVersion = createBuildVersionCheck(webCommit, (warning, target) => {
    setBuildMismatch(warning);
    setBuildReloadTarget(target);
  });
  onMount(() => {
    onCleanup(
      watchBuildVisibility(document, () => {
        void buildVersion.check();
      }),
    );
    void buildVersion.check();
  });
  onCleanup(buildVersion.cancel);

  const composerDrafts = new ComposerDrafts();
  const firstSession = new FirstSession();
  const sessionRevisions = new SessionRevisions();
  let draftOwner: string | undefined;
  let bootstrapped = false;
  let directoryGseq: string | undefined;
  let directoryWanted = 0n;
  let directoryTimer: (() => void) | undefined;
  let directoryInFlight = false;
  onCleanup(() => directoryTimer?.());

  let unreadCount = 0;
  const baseTitle =
    typeof document !== "undefined" ? document.title.replace(/^\(\d+\)\s+/, "").trim() || "Minar" : "Minar";
  const setUnreadCount = (next: number) => {
    unreadCount = next;
    if (typeof document !== "undefined") document.title = formatDocumentTitle(baseTitle, unreadCount);
  };

  const [panelStack, setPanelStack] = createSignal<PanelStack>([]);
  const panelView = createMemo(() => panelTop(panelStack()));
  const openInspectorTab = (tab: WorkbenchTab) => {
    setInspectorTabPref(tab);
    setInspectorOpenPref(true);
    if (tab !== "agents" && panelView()?.kind === "agent") panelNav.close();
  };
  const showInspectorTab = (tab: WorkbenchTab) => {
    if (leaveSettings()) openInspectorTab(tab);
  };
  const ledgerOpen = () => panelView()?.kind === "ledger" || (inspectorOpenPref() && inspectorTabPref() === "ledger");
  const subagentListOpen = () =>
    panelView()?.kind === "agents" ||
    (inspectorOpenPref() && inspectorTabPref() === "agents" && panelView()?.kind !== "agent");
  const teamBoardOpen = () =>
    view() === "chat" && (panelTab(panelView()) === "team" || (inspectorOpenPref() && inspectorTabPref() === "agents"));
  const boardPanelOpen = () => subagentListOpen() || teamBoardOpen();
  const docked = createDocked();
  const listMemory: ListMemory = { sessionId: "", scrollTop: 0 };
  let panelOpener: HTMLElement | null = null;
  let approvalsWanted = false;
  const restoreFocusAfterPanel = () =>
    queueMicrotask(() => {
      if (approvalsWanted) {
        approvalsWanted = false;
        document.querySelector<HTMLElement>(".approvals button:not([disabled])")?.focus();
        return;
      }
      const active = document.activeElement;
      if ((!active || active === document.body) && panelOpener?.isConnected) panelOpener.focus({ preventScroll: true });
    });
  const panelNav = createPanelNav({
    history: {
      get state() {
        return window.history.state;
      },
      pushState: (data, unused) => window.history.pushState(withoutModalMarker(data), unused),
      replaceState: (data, unused) => window.history.replaceState(data, unused),
      go: (delta) => window.history.go(delta),
    },
    token: randomUuid(),
    onChange: (stack, previous, how) => {
      if (!previous.length && stack.length && how === "push")
        panelOpener = document.activeElement as HTMLElement | null;
      if (!stack.length) Object.assign(listMemory, { sessionId: "", scrollTop: 0, childId: undefined, reveal: false });
      setPanelStack(stack);
      if (previous.length && !stack.length) restoreFocusAfterPanel();
    },
  });

  const wsUrl = () => {
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${window.location.host}/rpc`;
  };

  const safeRpc = createSafeRpc(dispatch);
  const purgeSessionCaches = (sid: string) => {
    subagents.purgeSubagentCaches(sid);
    usage.purgeUsageCaches(sid);
    sessionCrud.purgeChoiceCache(sid);
    composer.purgeSessionSendState(sid);
  };
  const clearDraftOwner = () => {
    composer.resetAllDraftState();
    draftOwner = undefined;
  };

  const client = new HarnessRpcClient({
    url: typeof window !== "undefined" ? wsUrl() : "ws://127.0.0.1:8787/rpc",
    onStatusChange: (status, detail) => {
      if (status === "connecting") setRecoveryPaused(false);
      dispatch({ type: "connection.status", status, error: detail ?? null });
      if (status === "connected") void buildVersion.check();
      else {
        bootstrapped = false;
        buildVersion.cancel();
        setBuildReloadTarget(undefined);
        bootstrap.setTimelineEnabled(false);
        bootstrap.setCatalogState("pending");
        directoryTimer?.();
        directoryTimer = undefined;
      }
    },
    onReconnect: connectAndBootstrap,
    onRecoveryPaused: () => setRecoveryPaused(true),
    onInitialized: (init) => {
      const scope = JSON.stringify([init.log_epoch, init.device.id]);
      if (draftOwner && draftOwner !== scope) clearDraftOwner();
      draftOwner = scope;
      let storage: Storage | undefined;
      try {
        storage = globalThis.localStorage;
      } catch {
        /* Disabled by the browser. */
      }
      composerDrafts.bind(storage, init.log_epoch, init.device.id, setActionFeedback);
      directoryGseq = undefined;
      directoryWanted = 0n;
      dispatch({
        type: "connection.initialized",
        serverInstanceId: init.server_instance_id,
        logEpoch: init.log_epoch,
        device: init.device,
        advertisedMethods: init.capabilities.methods ?? [],
      });
    },
    onNotification: (note) => {
      switch (note.type) {
        case "baseline.commit":
          for (const evt of note.baseline.timeline) {
            if (evt.type === "session.deleted" && typeof evt.data.session_id === "string") {
              composerDrafts.forget(evt.data.session_id);
              purgeSessionCaches(evt.data.session_id);
            }
          }
          composer.reconcileUnconfirmedSends(note.baseline.timeline);
          dispatch({ ...note, keepHome: composer.keepHome() });
          scheduleDirectoryRefresh(note.baseline.cutGseq);
          break;
        case "event": {
          if (needsPartBaseline(state().sessions[note.event.stream_id], note.event)) {
            void safeRpc(() => client.rebaselineTimeline());
            break;
          }
          const awayDecision = evaluateAwayNotification({
            event: note.event,
            hidden: typeof document !== "undefined" ? document.hidden : false,
            notifyEnabled: notifyPref(),
            permission: typeof Notification === "undefined" ? "unsupported" : Notification.permission,
            sessionTitle: state().sessions[note.event.stream_id]?.title,
          });
          if (awayDecision?.countUnread && typeof document !== "undefined") {
            setUnreadCount(nextUnreadCount(unreadCount, { hidden: document.hidden, decision: awayDecision }));
          }
          if (awayDecision?.shouldNotify && typeof Notification === "function") {
            try {
              const notification = new Notification(awayDecision.title, { body: awayDecision.body });
              notification.onclick = () => {
                try {
                  window.focus();
                } catch {
                  /* ignore */
                }
                openSession(awayDecision.sessionId);
                notification.close();
              };
            } catch {
              /* Ignore notification constructor error. */
            }
          }
          if (note.event.type === "session.deleted" && typeof note.event.data.session_id === "string") {
            composerDrafts.forget(note.event.data.session_id);
            purgeSessionCaches(note.event.data.session_id);
          }
          composer.reconcileUnconfirmedSends([note.event]);
          if (note.event.type === "run.started" && note.event.stream_id === state().activeSessionId)
            setActionFeedback("");
          if (note.event.type === "run.finished" && note.event.stream_id === state().activeSessionId) {
            setActionFeedback((prev) =>
              /正在停止|正在收尾|等待同步|finalizing/.test(prev)
                ? note.event.data.status === "cancelled"
                  ? "已停止"
                  : "回合已结束"
                : prev,
            );
          }
          dispatch({ type: "event.received", event: note.event, keepHome: composer.keepHome() });
          if (boardChanged(note.event.type) && note.event.stream_id === state().activeSessionId && boardPanelOpen()) {
            void subagents.refreshSubagents(note.event.stream_id, true);
          }
          if (
            note.event.type === "subagent.started" ||
            note.event.type === "subagent.completed" ||
            note.event.type === "subagent.failed"
          ) {
            const sid = note.event.stream_id;
            if (sid && sid === state().activeSessionId) {
              restartChildPollOnDispatch(note.event, subagents.childView(), subagents.restartChildPoll);
            }
          }
          if (
            (note.event.type === "provider.warning" && note.event.data?.code !== "PROVIDER_RETRYING") ||
            note.event.type === "run.finished"
          )
            void safeRpc(bootstrap.refreshProviders);
          if (
            note.event.type === "run.finished" ||
            note.event.type === "context.activated" ||
            note.event.type === "context.usage"
          ) {
            usage.setUsageRefreshPending(true);
          }
          break;
        }
        case "stream.snapshot":
          usage.noteStreamActivity(note.block.session_id);
          dispatch({ type: "stream.snapshot", block: note.block });
          break;
        case "stream.delta":
          usage.noteStreamActivity(note.delta.session_id);
          dispatch({ type: "stream.delta", delta: note.delta });
          break;
        case "watermark":
        case "resume.synced":
          scheduleDirectoryRefresh(note.gseq);
          break;
        case "server.warning":
          if (note.warning?.code === "SESSION_REVOKED") {
            auth.setAuthSession(null);
            dispatch({ type: "notice.push", message: "设备已被撤销或已过期，请重新配对" });
            break;
          }
          dispatch({ type: "notice.push", message: `Server warning: ${JSON.stringify(note.warning)}` });
          break;
      }
    },
    onCapabilityUnsupported: (method) => {
      dispatch({ type: "capability.unsupported", method });
    },
  });

  const warmDecision = makeDecisionWarmer(() => client.call("decision.warm", {}));

  const auth = useAuth({
    client,
    connectAndBootstrap,
    resetBootstrap: () => {
      bootstrapped = false;
    },
    openSettings,
    settingsDirty,
    setSettingsDirty,
    setActionFeedback,
  });
  const {
    authSession,
    pairCode,
    setPairCode,
    pairError,
    setPairError,
    pairBusy,
    restoreCookie,
    restoreLogin,
    retryRestore,
    refreshAuth,
    pairWith,
    handlePair,
    createPair,
    listDevices,
    revokeDevice,
    logoutFromSettings,
  } = auth;

  const ready = createMemo(() => !!authSession() && state().connection.status === "connected");
  const activeSession = createMemo(() => {
    const sid = state().activeSessionId;
    return sid ? (state().sessions[sid] ?? null) : null;
  });
  const activeSessionId = createMemo(() => activeSession()?.session_id ?? null);
  const activeEvents = createLogMemo(() => activeSession()?.events ?? []);
  const activeRunId = createMemo(() => activeSession()?.activeRunId ?? null);
  const activeArchived = createMemo(() => Boolean(activeSession()?.archived));
  const pendingPermissions = () => activeSession()?.pendingPermissions ?? [];
  const running = () => !!activeSession()?.activeRunId;
  const partitionedSessions = createMemo(() => partitionSessions(state().sessions));
  const activeSessions = createMemo(() => partitionedSessions().active);
  const archivedSessions = createMemo(() => partitionedSessions().archived);
  const backgroundJobs = createMemo(() => backgroundJobsFromEvents(activeEvents()));
  const runningBackgroundJobs = createMemo(() => backgroundJobs().filter((job) => job.state === "running"));
  const backgroundJobState = (status: string) =>
    (
      ({
        running: "正在运行",
        succeeded: "已完成",
        failed: "失败",
        timed_out: "超时",
        cancelled: "已取消",
        interrupted: "重启中断",
      }) as Record<string, string>
    )[status] ?? status;
  const canManage = createMemo(() =>
    (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("manage"),
  );
  const liveBlockList = createMemo(() => {
    const s = activeSession();
    return s ? Object.values(s.liveBlocks) : [];
  });
  const isUnsupported = (method: string) =>
    isMethodUnsupported(state().connection.advertisedMethods, state().connection.unsupportedMethods, method);

  const bootstrap = useRpcBootstrap({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    activeSession,
    timelineContainer,
  });

  function applyDirectory(directory: SessionDirectory) {
    const items = Array.isArray(directory?.items) ? directory.items : [];
    const current = directoryReplyIsCurrent(directory?.directory_gseq, directoryGseq);
    dispatch({
      type: "session.directory_synced",
      items,
      workspaces: current ? directory?.workspaces : undefined,
      openedArchive: bootstrap.openedArchive(),
      keepHome: composer.keepHome(),
    });
    if (directory?.directory_gseq !== undefined && current) directoryGseq = directory.directory_gseq;
  }

  function scheduleDirectoryRefresh(gseq: string) {
    if (BigInt(gseq) > directoryWanted) directoryWanted = BigInt(gseq);
    if (
      !client.isConnected ||
      directoryGseq === undefined ||
      directoryWanted <= BigInt(directoryGseq) ||
      directoryTimer !== undefined ||
      directoryInFlight
    )
      return;
    directoryTimer = visibleTimer(
      () => {
        directoryTimer = undefined;
        const connection = client.initResult;
        directoryInFlight = true;
        void refreshSessionDirectory(true).then((ok) => {
          directoryInFlight = false;
          if (ok || connection !== client.initResult) scheduleDirectoryRefresh("0");
        });
      },
      1200,
      true,
    );
  }

  async function refreshSessionDirectory(incremental = false): Promise<boolean> {
    const connection = client.initResult;
    const res = await safeRpc(() =>
      client.call<SessionDirectory>(
        "session.list",
        incremental && directoryGseq !== undefined
          ? { after_gseq: directoryGseq, limit: SESSION_DIRECTORY_LIMIT }
          : { limit: SESSION_DIRECTORY_LIMIT },
      ),
    );
    if (!res.ok || connection !== client.initResult) return false;
    applyDirectory(res.value);
    return true;
  }

  async function connectAndBootstrap() {
    try {
      const connection = await client.connect();
      const firstBootstrap = !bootstrapped;
      const boot = bootstrapSessionSubscription(client, {
        ...bootstrap.catalogTargets,
        applyDirectory,
        activeSession: () => state().activeSessionId,
        onError: (err) => dispatch({ type: "notice.push", message: err instanceof Error ? err.message : String(err) }),
      });
      const features = firstBootstrap ? safeRpc(() => bootstrap.loadMachineFeatures(connection)) : undefined;
      await boot;
      if (connection !== client.initResult) return;
      bootstrap.setTimelineFailed(false);
      bootstrap.setTimelineEnabled(true);
      if (!firstBootstrap) return;
      await features;
      if (connection !== client.initResult) return;
      bootstrapped = true;
      await safeRpc(() => usage.fetchUsageOnce(connection));
    } catch (err) {
      if (client.isConnected) bootstrap.setTimelineFailed(true);
      dispatch({ type: "notice.push", message: `连接失败：${err instanceof Error ? err.message : String(err)}` });
    }
  }

  const sessionCrud = useSessionCrud({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    canManage,
    activeSession,
    activeSessions,
    draftSession: () => state().activeSessionId ?? undefined,
    composerDrafts,
    firstSession,
    sessionRevisions,
    tierReady: bootstrap.tierReady,
    providerReady: bootstrap.providerReady,
    providerUnavailable: bootstrap.providerUnavailable,
    refreshSessionDirectory: () => refreshSessionDirectory(false),
    purgeSessionCaches,
    setSessionFilter,
    leaveSettings,
    setSheet,
    setUsageRefreshPending: (pending) => usage.setUsageRefreshPending(pending),
    setActionFeedback,
  });

  const usage = useUsagePolling({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    running,
    activeSession,
    activeEvents,
    currentTarget: sessionCrud.currentTarget,
  });

  const composer = useComposerSubmit({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    running,
    view,
    authSession,
    activeSession,
    activeSessionId,
    activeArchived,
    creating: sessionCrud.creating,
    providers: bootstrap.providers,
    catalogState: bootstrap.catalogState,
    checkWaitExpired: bootstrap.checkWaitExpired,
    providerStatus: bootstrap.providerStatus,
    currentTarget: sessionCrud.currentTarget,
    isUnsupported,
    firstSession,
    composerDrafts,
    sessionRevisions,
    homeWorkspace: sessionCrud.homeWorkspace,
    createDefaultSession: sessionCrud.createDefaultSession,
    refreshSessionDirectory: () => refreshSessionDirectory(false),
    setSessionFilter,
    setSheet,
    actionFeedback,
    setActionFeedback,
    getDraftOwner: () => draftOwner,
  });
  const { blockedSendMessage } = composer;

  createEffect(() => {
    if (!authSession() && draftOwner) untrack(clearDraftOwner);
  });
  createEffect(() => {
    const sid = composer.draftSession();
    if (ready() && sid && composerDrafts.localEnabled() && untrack(() => composerDrafts.recoverLocal(sid))) {
      setActionFeedback("已恢复本机文字草稿，未发送。");
    }
  });

  const subagents = useSubagentSync({
    client,
    safeRpc,
    state,
    ready,
    activeSession,
    activeSessionId,
    activeEvents,
    activeRunId,
    subagentListOpen,
    teamBoardOpen,
    boardPanelOpen,
  });

  // Kept explicit in App.tsx so subagent polling lifecycle invariants remain immediately auditable.
  const hasRunningSubagentInList = createMemo(
    () => subagentListOpen() && hasRunningSubagent(subagents.activeSubagents()),
  );
  const subagentTimerNeeded = createMemo(
    () => hasRunningSubagentInList() || subagents.childViewUnfinished() || subagents.runningSubagents() > 0,
  );
  createEffect(() => {
    const sid = state().activeSessionId;
    if (!sid || !hasRunningSubagentInList()) return;
    const id = visibleTimer(() => void subagents.refreshSubagents(sid), 5000);
    onCleanup(() => id());
  });
  createEffect(() => {
    if (!subagentTimerNeeded()) return;
    subagents.setSubagentListNow(Date.now());
    const id = visibleClock(() => subagents.setSubagentListNow(Date.now()), 1000);
    onCleanup(() => id());
  });

  createEffect(() => {
    const pv = panelView();
    untrack(() => {
      if (pv?.kind === "agent") {
        if (subagents.childView()?.id !== pv.childId) void subagents.openChildSession(pv.childId, pv.parentId);
      } else if (subagents.childView()) subagents.closeChildSession();
    });
  });
  createEffect(() => {
    const sid = state().activeSessionId ?? undefined;
    panelStack();
    if (sid) untrack(() => panelNav.followSession(sid));
  });

  const openSubagentList = () => {
    setInspectorTabPref("agents");
    setInspectorOpenPref(true);
    if (panelView()?.kind === "agent") panelNav.close();
  };
  const toggleSubagentList = () => {
    if (inspectorOpenPref() && inspectorTabPref() === "agents" && panelView()?.kind !== "agent")
      setInspectorOpenPref(false);
    else openSubagentList();
  };
  const toggleLedger = () => {
    if (inspectorOpenPref() && inspectorTabPref() === "ledger") setInspectorOpenPref(false);
    else openInspectorTab("ledger");
  };
  const openSubagent = (childId: string) => {
    setInspectorTabPref("agents");
    setInspectorOpenPref(true);
    panelNav.open({ kind: "agent", childId, parentId: state().activeSessionId ?? undefined });
  };

  const { loadToolContent, loadChildToolContent, loadMessageContent, loadChildMessageContent, fullMessageText } =
    createContentReaders({ client, safeRpc, state, dispatch, setChildView: subagents.setChildView });

  const {
    reverting,
    setRevertTarget,
    setRevertMode,
    setRevertProblem,
    resetRevertReview,
    canUndoRevert,
    handleUndoRevert,
    RevertDialog,
  } = createRevert({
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
    running: () => running(),
    isUnsupported: (method) => isUnsupported(method),
    fullMessageText,
    composerText: composer.composerText,
    setComposerText: composer.setComposerText,
    setActionFeedback,
  });

  const [shownReceipt, setShownReceipt] = createSignal<{ sessionId: string; runId: string }>();
  const canReadReceipt = createMemo(
    () => ready() && receiptAvailable(state().connection.advertisedMethods, state().connection.unsupportedMethods),
  );
  createEffect(() => {
    const shown = shownReceipt();
    if (shown && (!canReadReceipt() || shown.sessionId !== activeSessionId() || view() !== "chat"))
      setShownReceipt(undefined);
  });
  const openReceipt = (sessionId: string, runId: string) => {
    if (canReadReceipt() && sessionId === activeSessionId()) setShownReceipt({ sessionId, runId });
  };

  const queueWithdrawalEnabled = createMemo(() => {
    const { advertisedMethods, unsupportedMethods, device } = state().connection;
    return (
      ready() &&
      !activeArchived() &&
      canWithdrawInput(advertisedMethods, unsupportedMethods, device?.scopes ?? authSession()?.scopes ?? [])
    );
  });
  const cancelQueuedInput = async (sessionId: string, inputId: string): Promise<InputWithdrawal> =>
    queueWithdrawalEnabled() && sessionId === activeSessionId()
      ? withdrawInput(client, sessionId, inputId)
      : "unconfirmed";

  const [finding, setFinding] = createSignal(false);
  createEffect(on([activeSessionId, view], () => setFinding(false)));
  createEffect(() => {
    const container = timelineContainer(),
      content = timelineContent();
    if (!container || !content) return;
    onCleanup(
      followTimeline(container, content, {
        onUserScroll: ({ top, movingUp }) => {
          if (!finding() && movingUp && top < 96) void bootstrap.loadOlderHistory();
        },
      }),
    );
  });
  createEffect(
    on(
      activeSessionId,
      () => {
        const container = timelineContainer();
        if (container) resetTimelineFollow(container, { scrollToBottom: true });
      },
      { defer: true },
    ),
  );
  const [historySearchSession, setHistorySearchSession] = createSignal<string | null>(null);
  const historySearchAvailable = () => !!activeSessionId() && !isUnsupported("history.search");
  const openHistorySearch = () => {
    if (ready() && historySearchAvailable()) setHistorySearchSession(activeSessionId());
  };
  createEffect(() => {
    if (
      historySearchSession() &&
      (!ready() || !historySearchAvailable() || historySearchSession() !== activeSessionId() || view() !== "chat")
    ) {
      setHistorySearchSession(null);
    }
  });
  const jumpToHistoryHit = (sessionId: string, hit: HistorySearchHit): boolean => {
    if (activeSessionId() !== sessionId || hit.archived) return false;
    const root = timelineContent();
    const node = root ? revealMessage(root, hit.message_id) : null;
    if (!node?.getClientRects().length) return false;
    setHistorySearchSession(null);
    requestAnimationFrame(() => {
      if (activeSessionId() !== sessionId || !node.isConnected) return;
      node.scrollIntoView({ block: "center" });
      node.classList.add("history-jump-focus");
      setTimeout(() => node.classList.remove("history-jump-focus"), 1600);
    });
    return true;
  };

  const currentHostname = () => (typeof window !== "undefined" ? window.location.hostname : "127.0.0.1");
  const showLogin = () => isLanEntry(currentHostname()) && !authSession() && state().connection.status !== "connected";
  const pinUnsupported = () => isUnsupported("pin.toggle");

  createEffect(() => {
    const target = buildReloadTarget();
    if (
      !target ||
      !ready() ||
      !bootstrap.timelineEnabled() ||
      view() === "settings" ||
      hasActiveModal() ||
      composer.composerComposing() ||
      composerDrafts.hasDraft() ||
      composer.attachmentDrafts.hasDraft() ||
      Object.keys(composer.sendingSessions()).length ||
      composer.unconfirmedSends().size ||
      sessionCrud.creating() ||
      running() ||
      pendingPermissions().length ||
      Object.values(sessionCrud.submittingPermissions()).some(Boolean) ||
      sessionCrud.updatingSession() ||
      composer.stopInFlight()
    )
      return;
    if (claimBuildReload(target)) window.location.reload();
  });

  onMount(async () => {
    applyTheme();
    const media = typeof matchMedia === "function" ? matchMedia("(prefers-color-scheme: light)") : null;
    const onScheme = () => applyTheme();
    media?.addEventListener("change", onScheme);
    const beforeUnload = (e: BeforeUnloadEvent) => {
      if (settingsDirty() || composerDrafts.unsaved() || composer.attachmentDrafts.hasDraft()) {
        e.preventDefault();
        e.returnValue = "";
      }
    };
    window.addEventListener("beforeunload", beforeUnload);

    const onShortcut = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.altKey || e.isComposing) return;
      const key = e.key.toLowerCase();
      if (e.shiftKey ? !["o", "f"].includes(key) : !["k", "b", "j", "f"].includes(key)) return;
      if (showLogin() || hasActiveModal() || sessionCrud.createModalOpen()) return;
      if (key === "f") {
        if (!e.shiftKey && view() === "chat" && activeSessionId()) {
          e.preventDefault();
          setFinding(true);
          queueMicrotask(() => {
            const input = timelineContent()?.querySelector<HTMLInputElement>(".session-find input");
            input?.focus({ preventScroll: true });
            input?.select();
          });
        } else if (e.shiftKey && view() === "chat" && ready() && historySearchAvailable()) {
          e.preventDefault();
          openHistorySearch();
        }
        return;
      }
      e.preventDefault();
      if (key === "o") {
        if (view() === "chat" && ready()) sessionCrud.openCreateModal();
        return;
      }
      if (key === "b") {
        setSidebarCollapsed(!sidebarCollapsed());
        return;
      }
      if (key === "k") {
        setCmdOpen((v) => !v);
        return;
      }
      if (view() !== "chat") return;
      if (key === "j") {
        setInspectorOpenPref(!inspectorOpenPref());
        return;
      }
    };
    window.addEventListener("keydown", onShortcut);

    let dragDepth = 0;
    const isFiles = (e: DragEvent) => !!e.dataTransfer && Array.from(e.dataTransfer.types).includes("Files");
    const accepts = () => view() === "chat" && !!authSession() && !hasActiveModal() && !sessionCrud.createModalOpen();
    const enter = (e: DragEvent) => {
      if (!isFiles(e)) return;
      dragDepth++;
      if (accepts()) setFileDragging(true);
    };
    const leave = (e: DragEvent) => {
      if (!isFiles(e)) return;
      dragDepth = Math.max(0, dragDepth - 1);
      if (!dragDepth) setFileDragging(false);
    };
    const over = (e: DragEvent) => {
      if (!isFiles(e)) return;
      e.preventDefault();
      if (e.dataTransfer) e.dataTransfer.dropEffect = accepts() ? "copy" : "none";
    };
    const drop = (e: DragEvent) => {
      dragDepth = 0;
      setFileDragging(false);
      if (!isFiles(e) || e.defaultPrevented) return;
      e.preventDefault();
      if (accepts()) composer.attachmentDrafts.add(Array.from(e.dataTransfer?.files ?? []));
    };
    window.addEventListener("dragenter", enter);
    window.addEventListener("dragleave", leave);
    window.addEventListener("dragover", over);
    window.addEventListener("drop", drop);

    const onPopState = (event: PopStateEvent) => panelNav.popstate(event.state);
    window.addEventListener("popstate", onPopState);

    const fragments = watchLoginFragments(window, pairWith, async () => {
      setPairError("链接已失效：配对链接已过期或已被使用");
      return restoreCookie();
    });
    const authTimer = visibleTimer(() => void refreshAuth(), 12 * 60 * 60 * 1000);
    const wake = () => {
      client.wake();
      retryRestore();
    };
    const visible = () => {
      if (document.visibilityState === "visible" || !document.hidden) {
        setUnreadCount(nextUnreadCount(unreadCount, { hidden: false, decision: null }));
        wake();
      }
    };
    document.addEventListener("visibilitychange", visible);
    window.addEventListener("online", wake);

    onCleanup(() => {
      client.disconnect();
      media?.removeEventListener("change", onScheme);
      window.removeEventListener("beforeunload", beforeUnload);
      window.removeEventListener("keydown", onShortcut);
      window.removeEventListener("dragenter", enter);
      window.removeEventListener("dragleave", leave);
      window.removeEventListener("dragover", over);
      window.removeEventListener("drop", drop);
      window.removeEventListener("popstate", onPopState);
      panelNav.dispose();
      fragments.dispose();
      authTimer();
      document.removeEventListener("visibilitychange", visible);
      window.removeEventListener("online", wake);
      setUnreadCount(0);
    });

    if (!(await fragments.initial)) void restoreLogin();
  });

  let lastPending = 0;
  createEffect(() => {
    const n = pendingPermissions().length;
    if (n > lastPending) {
      setSheet((s) => (s === "controls" || s === "sessions" || s === "quota" ? null : s));
      untrack(() => {
        if (!docked() && ledgerOpen()) panelNav.close();
      });
    }
    lastPending = n;
  });

  const selectSession = (sess: SessionView) => {
    bootstrap.setOpenedArchive(sess.archived ? sess.session_id : null);
    if (state().activeSessionId !== sess.session_id) setActionFeedback("");
    dispatch({ type: "session.select", sessionId: sess.session_id });
    setSheet(null);
  };

  const [approvalInboxOpen, setApprovalInboxOpen] = createSignal(false);
  const approvalInboxSupported = createMemo(() => {
    const { advertisedMethods, unsupportedMethods, device } = state().connection;
    return approvalInboxAvailable(advertisedMethods, unsupportedMethods, device?.scopes ?? authSession()?.scopes ?? []);
  });
  const currentApprovalCount = createMemo(() => pendingPermissions().length);
  const { pendingBadge } = createApprovalBadge({
    client,
    ready,
    approvalInboxSupported,
    approvalInboxOpen,
    currentApprovalCount,
  });
  /** Shows a session from wherever the user is, for example from a notification while the settings page is open. */
  function openSession(sessionId: string, title?: string) {
    if (!state().sessions[sessionId] && title !== undefined) {
      dispatch({ type: "session.directory_synced", items: [{ session_id: sessionId, title }] });
    }
    const session = state().sessions[sessionId];
    if (!session || (view() === "settings" && !leaveSettings())) return;
    selectSession(session);
    if (panelView()) panelNav.close();
    setApprovalInboxOpen(false);
  }
  const openInboxSession = (item: InboxSession) => {
    if (ready() && approvalInboxSupported()) openSession(item.session_id, item.title);
  };
  createEffect(() => {
    if (!authSession() || (ready() && !approvalInboxSupported())) setApprovalInboxOpen(false);
  });

  const { tower, towerBusy, refreshTower } = createLedgerReader({
    client,
    safeRpc,
    activeSession,
    ready,
    ledgerOpen,
    setSubagentCountsBySession: subagents.setSubagentCountsBySession,
  });

  const waitingSince = createMemo(() => {
    const sid = activeSessionId();
    if (!sid) return null;
    const evs = activeEvents();
    const rid = activeRunId();
    let startedAt: number | undefined;
    let endedAt = 0;
    for (let i = evs.length - 1; i >= 0; i--) {
      const e = evs[i];
      if (startedAt === undefined && rid && e.type === "run.started" && e.run_id === rid) startedAt = e.at_ms;
      if (endedAt === 0 && e.type === "run.finished") endedAt = e.at_ms ?? 0;
      if ((startedAt !== undefined || !rid) && endedAt !== 0) break;
    }
    const optimistic = composer.sendingSince()[sid];
    return startedAt ?? (optimistic && optimistic > endedAt ? optimistic : null);
  });

  const waitingMeta = createMemo(() => {
    const since = waitingSince();
    if (!since) return null;
    const evs = activeEvents();
    const rid = activeRunId();
    const live = liveBlockList();
    const phase = runPhaseLabel(evs, rid, live.length > 0, latestLiveBlockSeq(live));
    const act = runActivity(evs, rid, subagents.runningSubagents());
    const liveProg = liveThinkingProgress(live);
    const lastOutputAtMs =
      act.lastOutputAtMs === null
        ? liveProg.lastLiveAtMs
        : liveProg.lastLiveAtMs === null
          ? act.lastOutputAtMs
          : Math.max(act.lastOutputAtMs, liveProg.lastLiveAtMs);
    return {
      since,
      phase,
      activity: act.activity,
      lastOutputAtMs,
      thinkingTokens: act.activity === "思考中" ? liveProg.thinkingTokens : null,
    };
  });

  const waiting = createMemo(() => {
    const meta = waitingMeta();
    if (!meta) return null;
    const now = usage.nowMs();
    return {
      seconds: Math.max(0, Math.floor((now - meta.since) / 1000)),
      phase: meta.phase,
      activity: meta.activity,
      thinkingTokens: meta.thinkingTokens,
      lastOutputSeconds:
        meta.lastOutputAtMs === null ? null : Math.max(0, Math.floor((now - meta.lastOutputAtMs) / 1000)),
    };
  });

  const statusLine = (elapsed = true) => {
    if (actionFeedback()) return zhOnly(actionFeedback());
    if (composer.sending()) return "正在发送消息，等待服务端确认…";
    if (composer.currentUnconfirmedSend()) return UNCONFIRMED_SEND_HINT;
    if (!ready()) {
      if (recoveryPaused()) return "历史同步失败，自动重连已暂停";
      return state().connection.status === "connecting"
        ? "正在连接服务，连接就绪前无法发送"
        : "连接已断开，正在自动重连，重连前无法发送";
    }
    if (pendingPermissions().length > 0) return `等你批准 ${pendingPermissions().length} 项`;
    if (!running()) {
      if (composer.routeChecking()) return ROUTE_CHECKING_HINT;
      if (
        bootstrap.checkWaitExpired() &&
        providerAvailability(bootstrap.providerStatus(sessionCrud.currentTarget().provider_id)) === "checking"
      ) {
        return "登录检查超时，发送时由服务端验证";
      }
      return activeSession() ? "空闲" : "";
    }
    if (!elapsed) return "运行中";
    const w = waiting();
    return `运行中${w ? ` ${formatElapsed(w.seconds)}` : ""}${w?.activity ? ` · ${w.activity}` : ""}`;
  };
  const announcedStatus = createMemo(() => statusLine(false));
  const statusTone = () =>
    !ready() || actionFeedback() || composer.sending()
      ? ""
      : pendingPermissions().length > 0
        ? " attn"
        : running()
          ? " run"
          : "";
  const shortModel = (id: string) =>
    modelLabel(id, state().availableModels, sessionCrud.currentTarget().provider_id).replace(/\s\(.*\)$/, "");
  const selection = () =>
    activeSession()?.auto_tier_selection ?? {
      tier_auto: false,
      effort_auto: false,
      baseline_tier: activeSession()?.baseline_tier ?? "med",
      baseline_effort: activeSession()?.thinking ?? "medium",
    };
  const mobileSummary = () => {
    const s = activeSession();
    if (!s) return "未选择会话";
    const t = sessionCrud.currentTarget();
    const tier =
      bootstrap.autoConfig()?.auto_tier && bootstrap.autoConfig()?.auto_tier_mode === "tier" && selection().tier_auto
        ? "自动"
        : s.baseline_tier;
    return `${tier} · ${t.model_id ? shortModel(t.model_id) : "未选模型"} · 思考：${selection().effort_auto && bootstrap.autoConfig()?.auto_tier ? "自动" : thinkingLabel(t.default_thinking)}`;
  };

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

  const titleDetails = createMemo((): Array<[string, JSX.Element]> => {
    const s = activeSession();
    if (!s) return [];
    const t = sessionCrud.currentTarget();
    return [
      ["工作区", <span class="mono">{s.workspacePath ?? s.workspaceId ?? "default"}</span>],
      ["会话 ID", <span class="mono">{s.session_id}</span>],
      ["基准档位", s.baseline_tier],
      ["当前档位", s.active_tier],
      [
        "生效模型",
        <span class="mono">
          {t.provider_id || "—"} / {t.model_id || "—"}
        </span>,
      ],
      ["思考", thinkingLabel(t.default_thinking)],
      ["权限", policyLabel(s.policyId)],
      ["状态", running() ? "运行中" : "空闲"],
    ];
  });

  const controlsProps = () => ({
    hasSession: !!activeSession(),
    tiers: state().tiers,
    tierReady: (t: string) => bootstrap.tierReady(t as Tier),
    baselineTier: activeSession()?.baseline_tier,
    autoConfig: bootstrap.autoConfig(),
    selection: selection(),
    target: sessionCrud.currentTarget(),
    providers: bootstrap.providers(),
    pool: state().availableModels,
    updating: sessionCrud.updatingSession(),
    running: running(),
    policyId: activeSession()?.policyId,
    delivery: composer.delivery(),
    onTier: (v: string) =>
      void (v === "auto"
        ? sessionCrud.changeSession({ auto_tier_selection: { ...selection(), tier_auto: true } })
        : sessionCrud.changeSession({ baseline_tier: v, explicit_model: null, thinking: null })),
    onModel: (picked: TierBindingTarget) => {
      const key = picked.provider_id + "/" + picked.model_id;
      const t = restoreThinking(
        picked,
        activeSession()?.thinkingByModel?.[key],
        bootstrap.providers().find((p) => p.provider_id === picked.provider_id),
        state().availableModels,
      );
      void sessionCrud.changeSession({ explicit_model: key, thinking: t.default_thinking }, t);
    },
    onAutoThinking: () =>
      void sessionCrud.changeSession({ auto_tier_selection: { ...selection(), effort_auto: true } }),
    onBaseline: (v: string) => {
      const s = selection();
      void sessionCrud.changeSession({
        auto_tier_selection: {
          ...s,
          ...(bootstrap.autoConfig()?.auto_tier_mode === "tier" ? { baseline_tier: v } : { baseline_effort: v }),
        },
      });
    },
    onPolicy: (v: string) => void sessionCrud.changeSession({ policy_id: v }),
    onDelivery: composer.setDelivery,
    onRecheck: async (id: string) => {
      await safeRpc(() => client.call("provider.check", { provider_id: id }));
      await safeRpc(bootstrap.refreshProviders);
    },
    onConfigure: () => openSettings("providers"),
  });

  const tierAutoMode = () => !!bootstrap.autoConfig()?.auto_tier && bootstrap.autoConfig()?.auto_tier_mode === "tier";
  const effortAutoMode = () =>
    !!bootstrap.autoConfig()?.auto_tier && (bootstrap.autoConfig()?.auto_tier_mode ?? "effort") === "effort";
  const targetInvalid = () =>
    usage.currentProvider()?.selection_status === "provider_deleted" ||
    sessionCrud.currentTarget().selection_status === "provider_deleted";
  const currentWindow = createMemo(() => getSessionTimelineProjection(activeEvents()).window);
  const completedRunUsage = createMemo(() => {
    let last: TurnUsageSummary | undefined;
    for (const u of getSessionTimelineProjection(activeEvents()).turnUsages.values()) last = u;
    return last;
  });
  const liveActiveTurnUsage = createMemo(() => (running() ? (usage.activeTurnUsage() ?? undefined) : undefined));
  const lastRunUsage = createMemo(() => liveActiveTurnUsage() ?? completedRunUsage());

  const pillProps = () => ({
    target: sessionCrud.currentTarget(),
    providers: bootstrap.providers(),
    pool: state().availableModels,
    tiers: state().tiers,
    tierReady: (t: string) => bootstrap.tierReady(t as Tier),
    tierValue: activeSession()?.baseline_tier,
    tierAuto: tierAutoMode() && selection().tier_auto,
    tierAutoEnabled: tierAutoMode(),
    thinkingAuto: effortAutoMode() && selection().effort_auto,
    thinkingAutoEnabled: effortAutoMode(),
    thinkingBaseline: selection().baseline_effort,
    disabled: !ready() || sessionCrud.updatingSession() || running() || !activeSession(),
    invalid: targetInvalid(),
    summary: mobileSummary(),
    onModel: controlsProps().onModel,
    onThinking: (level: ThinkingLevel) => {
      const raw = sessionCrud.currentTarget();
      const t = displayTarget(
        raw,
        bootstrap.providers().find((p) => p.provider_id === raw.provider_id),
      );
      const explicit =
        level === "persistent" || t.model_id !== raw.model_id
          ? { explicit_model: t.provider_id + "/" + t.model_id }
          : {};
      void sessionCrud.changeSession(
        {
          ...explicit,
          thinking: level,
          ...(selection().effort_auto ? { auto_tier_selection: { ...selection(), effort_auto: false } } : {}),
        },
        { ...t, default_thinking: level },
      );
    },
    onAutoThinking: controlsProps().onAutoThinking,
    onTier: controlsProps().onTier,
    onRecheck: controlsProps().onRecheck,
    onManageModels: () => openSettings("tiers"),
    onConfigure: () => openSettings("providers"),
  });

  const quotaOrder = ["agy:gemini", "claude:weekly", "gpt:subscription"];
  const quotaProps = createMemo(() => {
    const cacheState = usage.promptCacheState();
    return {
      current:
        running() || usage.currentProvider()?.provider_id === sessionCrud.currentTarget().provider_id
          ? usage.currentProvider()
          : null,
      order: quotaOrder,
      chatGptFast: latestChatGptFast(activeEvents()),
      buckets: state().quotaBuckets,
      cacheMs: cacheState.remainingMs,
      cacheState,
      cacheKeepalive: usage.cacheKeepalive(),
      cacheEvents: activeEvents(),
      turnRunning: running(),
      connection: state().connection.status,
      onRefresh: () => void usage.refreshQuota(),
      refreshing: usage.quotaRefreshing(),
      deviceId: state().connection.device?.id,
    };
  });
  const expiringQuota = () =>
    activeSession()
      ? selectExpiringQuotaWindow({
          current: quotaProps().current,
          buckets: state().quotaBuckets,
          nowMs: usage.nowMs(),
        })
      : null;

  const inspectorData = createInspectorData({
    client,
    safeRpc,
    ready,
    inspectorOpen: inspectorOpenPref,
    inspectorTab: inspectorTabPref,
    activeSession,
    activeEvents,
    advertisedMethods: () => state().connection.advertisedMethods,
    unsupportedMethods: () => state().connection.unsupportedMethods,
    autoMakefun: bootstrap.autoMakefun,
    setActionFeedback,
    refreshSessionDirectory: () => refreshSessionDirectory(false),
  });

  const commandItems = createMemo<CommandPaletteItem[]>(() => {
    const items: CommandPaletteItem[] = [
      {
        id: "new-session",
        category: "操作",
        label: "新建会话",
        hint: "Ctrl+Shift+O",
        keywords: "new create session",
        onSelect: () => {
          if (view() === "settings" && !leaveSettings()) return;
          sessionCrud.openCreateModal();
        },
      },
      {
        id: "fork-session",
        category: "操作",
        label: "从当前节点 Fork 新分支",
        hint: "保留 KV-Cache",
        keywords: "fork branch session",
        onSelect: () => {
          if (leaveSettings()) void sessionCrud.handleForkSession(undefined, "当前节点");
        },
      },
      {
        id: "toggle-sidebar",
        category: "操作",
        label: sidebarCollapsed() ? "展开左侧会话栏" : "收起左侧会话栏",
        hint: "Ctrl+B",
        keywords: "sidebar left",
        onSelect: () => setSidebarCollapsed(!sidebarCollapsed()),
      },
      {
        id: "toggle-inspector",
        category: "操作",
        label: inspectorOpenPref() ? "收起右侧检查器" : "展开右侧工作台检查器",
        hint: "Ctrl+J",
        keywords: "inspector panel right",
        onSelect: () => setInspectorOpenPref(!inspectorOpenPref()),
      },
      {
        id: "open-settings",
        category: "操作",
        label: view() === "settings" ? "返回对话工作台" : "打开设置中心",
        hint: "模型/供应商/自动化/MCP",
        keywords: "settings config",
        onSelect: () => (view() === "settings" ? void leaveSettings() : openSettings()),
      },
      {
        id: "tab-diff",
        category: "检查器",
        label: "文件变更 & 三向回退预览",
        hint: "Inspector · Diff",
        keywords: "diff revert blake3",
        onSelect: () => showInspectorTab("diff"),
      },
      {
        id: "tab-context",
        category: "检查器",
        label: "上下文构成 & 缓存守卫",
        hint: "Inspector · Context",
        keywords: "context cache window health",
        onSelect: () => showInspectorTab("context"),
      },
      {
        id: "tab-jobs",
        category: "检查器",
        label: "后台作业 & 守护进程",
        hint: "Inspector · Jobs",
        keywords: "jobs daemon",
        onSelect: () => showInspectorTab("jobs"),
      },
      {
        id: "tab-agents",
        category: "检查器",
        label: "子代理与团队树",
        hint: "Inspector · Agents",
        keywords: "subagent team agents",
        onSelect: () => showInspectorTab("agents"),
      },
      {
        id: "tab-ledger",
        category: "检查器",
        label: "记忆账本 & Pin 约束",
        hint: "Inspector · Ledger",
        keywords: "ledger pin note tower",
        onSelect: () => showInspectorTab("ledger"),
      },
      {
        id: "tab-auto",
        category: "检查器",
        label: "定时自动化任务",
        hint: "Inspector · Auto",
        keywords: "automation schedule cron interval",
        onSelect: () => showInspectorTab("auto"),
      },
      {
        id: "theme-obsidian",
        category: "主题",
        label: "切换主题：曜石暗 (Obsidian Dark)",
        hint: "默认",
        keywords: "theme obsidian dark",
        onSelect: () => setThemePref("dark"),
      },
      {
        id: "theme-charcoal",
        category: "主题",
        label: "切换主题：暖炭暗 (Charcoal Dark)",
        hint: "暖炭",
        keywords: "theme charcoal warm",
        onSelect: () => setThemePref("charcoal"),
      },
      {
        id: "theme-ivory",
        category: "主题",
        label: "切换主题：纸白亮 (Ivory Light)",
        hint: "浅色",
        keywords: "theme ivory light",
        onSelect: () => setThemePref("light"),
      },
    ];
    if (historySearchAvailable()) {
      items.splice(2, 0, {
        id: "history-search",
        category: "操作",
        label: "全局历史消息搜索",
        hint: "Ctrl+Shift+F",
        keywords: "history search",
        onSelect: openHistorySearch,
      });
    }
    for (const s of activeSessions().slice(0, 30)) {
      items.push({
        id: `session:${s.session_id}`,
        category: "会话",
        label: s.title || "未命名会话",
        hint: s.workspacePath ?? s.workspaceId ?? "default",
        keywords: `${s.session_id} ${s.workspacePath ?? ""}`,
        onSelect: () => {
          if (view() === "settings" && !leaveSettings()) return;
          selectSession(s);
        },
      });
    }
    return items;
  });

  const sessionPanel = () => (
    <SessionPanel
      parts={partitionedSessions()}
      activeSessionId={state().activeSessionId}
      nowMs={usage.sidebarNowMs()}
      creating={sessionCrud.creating()}
      offline={!ready()}
      createUnsupported={isUnsupported("session.create")}
      canManage={canManage()}
      archivingId={sessionCrud.archivingId()}
      deleting={sessionCrud.deletingSession()}
      filter={sessionFilter()}
      onFilter={setSessionFilter}
      onCreate={() => {
        if (leaveSettings()) sessionCrud.openCreateModal();
      }}
      onSelect={(s) => {
        if (leaveSettings()) selectSession(s);
      }}
      onArchive={(s, archive) => void sessionCrud.handleArchiveToggle(s, archive)}
      onRename={sessionCrud.requestRename}
      onDelete={sessionCrud.requestDeleteSession}
    />
  );

  const globalActions = () => (
    <GlobalActions
      health={usage.systemHealth()}
      onOpenHealth={() => showInspectorTab("context")}
      quota={<QuotaIndicator {...quotaProps()} />}
      settingsActive={view() === "settings"}
      onSettings={() => (view() === "settings" ? void leaveSettings() : openSettings())}
    />
  );

  const stopButton = (extraClass = "", offline = false) => (
    <button
      type="button"
      class={`stop-btn ${running() ? "active" : ""} ${extraClass}`}
      disabled={(!offline && !ready()) || composer.stopping() || !running() || isUnsupported("turn.interrupt")}
      title={
        !offline && !ready()
          ? "连接已断开，等待重新连接"
          : isUnsupported("turn.interrupt")
            ? "当前服务不支持停止"
            : running()
              ? "停止当前回合（后台子代理继续运行）"
              : "当前没有运行中的回合"
      }
      onClick={composer.handleStopRun}
    >
      <Icon name="stop" size={14} />
      <span class="stop-text">
        {composer.stopping() ? "正在停止…" : isUnsupported("turn.interrupt") ? "停止不可用" : "停止"}
      </span>
    </button>
  );

  const approvals = () => (
    <ApprovalCards
      items={pendingPermissions()}
      submitting={sessionCrud.submittingPermissions()}
      unsupported={isUnsupported("permission.reply")}
      nowMs={usage.nowMs()}
      canManage={canManage()}
      onReply={(id, d, rule) => void sessionCrud.handlePermissionReply(id, d, rule)}
    />
  );

  const banners = () => (
    <div class="banners">
      <Show when={buildMismatch()}>
        <div class="banner warn" role="alert">
          <Icon name="alert" size={15} />
          <span>{zhOnly(buildMismatch())}</span>
          <button type="button" onClick={() => window.location.reload()}>
            刷新网页
          </button>
        </div>
      </Show>
      <Show when={authSession() && (recoveryPaused() || (ready() && bootstrap.timelineFailed()))}>
        <div class="banner warn" role="alert">
          <span>
            {recoveryPaused() ? "多次读取历史失败，自动重连已暂停。" : "未能同步历史。"}重试只会重新连接，不会重发消息。
          </span>
          <button
            type="button"
            onClick={() => {
              bootstrap.setTimelineFailed(false);
              void connectAndBootstrap();
            }}
          >
            重新连接
          </button>
        </div>
      </Show>
      <Show when={authSession() && !recoveryPaused() && state().connection.status !== "connected"}>
        <div class="banner thin conn" role="status">
          <span class={`status-dot status-${state().connection.status}`} aria-hidden="true" />
          <span>
            {state().connection.status === "connecting" ? "正在连接…" : "连接已断开，正在自动重连；恢复后自动补齐消息"}
          </span>
        </div>
      </Show>
      <QuotaBanners
        warnings={quotaWarnings(activeEvents())}
        buckets={state().quotaBuckets}
        current={usage.currentProvider()}
        nowMs={usage.nowMs()}
      />
      <Show when={!authSession() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>尚未登录：先配对；已配对请等待重新连接</span>
        </div>
      </Show>
      <Show when={view() !== "chat" && actionFeedback() && !showLogin()}>
        <div class="banner info" role="status">
          <Icon name="info" size={15} />
          <span>{zhOnly(actionFeedback())}</span>
          <button type="button" class="icon-btn" aria-label="关闭" onClick={() => setActionFeedback("")}>
            <Icon name="close" size={14} />
          </button>
        </div>
      </Show>
      <Show when={pairError() && !showLogin()}>
        <div role="alert" class="banner warn">
          <Icon name="alert" size={15} />
          <span>{zhOnly(pairError())}</span>
          <button type="button" class="icon-btn" aria-label="关闭" onClick={() => setPairError("")}>
            <Icon name="close" size={14} />
          </button>
        </div>
      </Show>
      <For each={state().notices}>
        {(msg, idx) => (
          <div class="banner" role="alert">
            <Icon name="info" size={15} />
            <div class="banner-text">
              {zhOnly(explainError(msg))}
              <details class="raw">
                <summary>原始信息</summary>
                <pre>{msg}</pre>
              </details>
            </div>
            <button
              type="button"
              class="icon-btn"
              aria-label="关闭此提示"
              onClick={() => dispatch({ type: "notice.clear", index: idx() })}
            >
              <Icon name="close" size={14} />
            </button>
          </div>
        )}
      </For>
    </div>
  );

  const ledgerCount = () => (activeSession()?.pinnedItems.length ?? 0) + (activeSession()?.ledgerNotes.length ?? 0);
  const ledgerPanel = () => {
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
          .call<{ team_board?: TeamBoard }>("session.subagents", {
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
          ready() &&
          state().connection.advertisedMethods.includes("ledger.evidence") &&
          !isUnsupported("ledger.evidence") &&
          (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("read")
            ? (address) => client.call("ledger.evidence", address)
            : undefined
        }
        noteActions={inspectorData.ledgerNoteActions()}
        onRefreshTower={() => void refreshTower()}
        onTogglePin={(kind, id, pinned) => void sessionCrud.handleTogglePin(kind, id, pinned)}
      />
    );
  };

  const panelAgent = () => {
    const pv = panelView();
    return pv?.kind === "agent"
      ? subagents.activeSubagents().find((child) => child.child_id === pv.childId)
      : undefined;
  };
  const panelBoard = () => subagents.teamBoards()[state().activeSessionId ?? ""];
  const teamCount = () => panelBoard()?.cards.length ?? 0;
  const topTitle = () =>
    view() === "settings" ? "设置" : activeSession() ? activeSession()!.title || "未命名会话" : "Minar";

  return (
    <Show
      when={!showLogin()}
      fallback={
        <div class="login-page">
          {banners()}
          <form class="login-card" onSubmit={handlePair}>
            <div class="brand">
              <span class="logo" aria-hidden="true">
                M
              </span>
              Minar
            </div>
            <h1>连接到 Minar</h1>
            <p class="muted">手机请扫电脑“手机配对”页上的二维码，配对一次即可；也可以在这里输入配对码。</p>
            <Show when={pairError()}>
              <p role="alert" class="pair-error">
                {zhOnly(pairError())}
              </p>
            </Show>
            <input
              type="text"
              inputmode="text"
              autocapitalize="characters"
              autocomplete="one-time-code"
              spellcheck={false}
              aria-label="配对码"
              placeholder={isLanEntry(currentHostname()) ? "手机配对码 XXXX-XXXX" : "电脑主密钥或配对码"}
              value={pairCode()}
              onInput={(e) => setPairCode(e.currentTarget.value)}
            />
            <button type="submit" class="btn-primary" disabled={pairBusy()}>
              {pairBusy() ? "正在配对…" : "配对并连接"}
            </button>
            <Show when={actionFeedback()}>
              <p role="status" class="muted">
                {zhOnly(actionFeedback())}
              </p>
            </Show>
          </form>
        </div>
      }
    >
      <div
        class={`app view-${view()}${inspectorOpenPref() && view() === "chat" ? " panel-open" : ""}${view() === "chat" && sidebarCollapsed() ? " side-collapsed" : ""}${composerFocused() ? " is-typing" : ""}`}
      >
        <SidebarFrame authSession={authSession} ready={ready}>
          <aside class="sidebar" aria-label="会话侧栏">
            <div class="brand">
              <span class="logo" aria-hidden="true">
                M
              </span>
              <span class="brand-name">Minar</span>
              <span class="brand-ver mono">Studio v2</span>
              <span
                class={`status-dot status-${state().connection.status}`}
                role="img"
                aria-label={`连接：${connectionLabel(state().connection.status)}`}
                title={`连接：${connectionLabel(state().connection.status)}`}
              />
              <span class="spacer" />
              <Show when={view() === "chat"}>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="全局命令面板"
                  title="全局命令面板（Ctrl+K）"
                  onClick={() => setCmdOpen(true)}
                >
                  <Icon name="search" size={15} />
                </button>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="收起侧栏"
                  title="收起侧栏（Ctrl+B）"
                  onClick={() => setSidebarCollapsed(true)}
                >
                  <Icon name="sidebar" size={15} />
                </button>
              </Show>
            </div>
            <Show
              when={view() === "chat"}
              fallback={
                <>
                  <button type="button" class="nav-item back-link" onClick={leaveSettings}>
                    <Icon name="back" />
                    <span>返回对话</span>
                  </button>
                  <SettingsNav section={settingsSection()} onSection={setSettingsSection} />
                </>
              }
            >
              {sessionPanel()}
              {globalActions()}
            </Show>
          </aside>
        </SidebarFrame>

        <fieldset class="auth-controls" data-region="main">
          <header class="topbar">
            <button
              type="button"
              class="icon-btn touch mobile-only"
              aria-label={view() === "settings" ? "返回对话" : "会话列表"}
              onClick={() => (view() === "settings" ? leaveSettings() : setSheet("sessions"))}
            >
              <Icon name={view() === "settings" ? "back" : "menu"} size={20} />
            </button>
            <Show when={view() === "chat" && sidebarCollapsed()}>
              <button
                type="button"
                class="icon-btn desktop-only side-expand"
                aria-label="展开侧栏"
                title="展开侧栏（Ctrl+B）"
                onClick={() => setSidebarCollapsed(false)}
              >
                <Icon name="sidebar" />
              </button>
            </Show>
            <span
              class={`status-dot status-${state().connection.status} mobile-only`}
              role="img"
              aria-label={`连接：${connectionLabel(state().connection.status)}`}
            />
            <Show when={view() === "chat" && activeSession()}>
              <span
                class="top-ws crumb-dir mono desktop-only"
                title={activeSession()?.workspacePath ?? activeSession()?.workspaceId}
              >
                {activeSession()?.workspacePath ?? activeSession()?.workspaceId ?? "default"}
              </span>
              <span class="crumb-sep desktop-only" aria-hidden="true">
                /
              </span>
            </Show>
            <TitleButton title={topTitle()} details={view() === "chat" ? titleDetails() : undefined} />
            <Show when={view() === "chat" && running()}>
              <span class="live-chip desktop-only">
                <span class="s-dot run-dot dot-live" aria-hidden="true" />
                <span>运行中</span>
              </span>
            </Show>
            <span class="spacer" />
            <Show when={ready() && approvalInboxSupported()}>
              <button
                type="button"
                class="icon-btn touch approval-inbox-trigger"
                aria-label={`跨会话待审批${pendingBadge() ? " " + pendingBadge() + " 项" : ""}`}
                title="跨会话待审批"
                onClick={() => {
                  setSheet(null);
                  setApprovalInboxOpen(true);
                }}
              >
                <Icon name="shield" size={18} />
                <Show when={pendingBadge()}>
                  {(count) => (
                    <span class="approval-badge" aria-hidden="true">
                      {count()}
                    </span>
                  )}
                </Show>
              </button>
            </Show>
            <Show
              when={
                !isLanEntry(currentHostname()) && authSession()?.scopes.includes("manage") && authSession()?.csrf_token
              }
              keyed
            >
              {(csrf) => <PersistentCompanion csrf={csrf} />}
            </Show>
            <Show when={view() === "settings" && (running() || pendingPermissions().length > 0)}>
              <button
                type="button"
                class={`top-alert${pendingPermissions().length > 0 ? " attn" : ""}`}
                onClick={() => void leaveSettings()}
              >
                <span class="s-dot" aria-hidden="true" />
                <span class="truncate">
                  {pendingPermissions().length > 0 ? `${pendingPermissions().length} 项等你批准` : "会话运行中"} ·
                  回到对话
                </span>
              </button>
              <Show when={running()}>
                <span class="desktop-only">{stopButton("compact")}</span>
              </Show>
            </Show>
            <Show when={view() === "chat"}>
              <button
                type="button"
                class="top-pill desktop-only"
                title="全局命令面板（Ctrl+K）"
                onClick={() => setCmdOpen(true)}
              >
                <span class="mono" style={{ "font-size": "11px" }}>
                  ⌘K
                </span>
                <span>命令</span>
              </button>
              <Show when={activeSession()}>
                <button
                  type="button"
                  class="top-pill desktop-only"
                  disabled={!ready() || sessionCrud.forking()}
                  title="从当前节点创建分支，共享 KV-Cache 前缀"
                  onClick={() => void sessionCrud.handleForkSession(undefined, "当前节点")}
                >
                  <Icon name="fork" size={13} />
                  <span>{sessionCrud.forking() ? "分支中…" : "Fork"}</span>
                </button>
              </Show>
              <Show when={historySearchAvailable()}>
                <button
                  type="button"
                  class="icon-btn touch"
                  aria-label="搜索会话历史"
                  title="搜索会话历史（Ctrl+Shift+F）"
                  aria-keyshortcuts="Control+Shift+F Meta+Shift+F"
                  disabled={!ready()}
                  onClick={openHistorySearch}
                >
                  <Icon name="search" size={17} />
                </button>
              </Show>
              <Show when={subagents.subagentCount() > 0}>
                <SubagentButtons
                  running={subagents.runningSubagents()}
                  total={subagents.subagentCount()}
                  active={inspectorOpenPref() && inspectorTabPref() === "agents"}
                  onOpen={toggleSubagentList}
                />
              </Show>
              <button
                type="button"
                class={`top-pill desktop-only insp-toggle${inspectorOpenPref() ? " active" : ""}`}
                aria-pressed={inspectorOpenPref()}
                aria-label="切换右侧工作台检查器"
                title="工作台检查器：变更 / 上下文 / 作业 / 账本 / 自动化（Ctrl+J）"
                onClick={() => setInspectorOpenPref(!inspectorOpenPref())}
              >
                <Show when={inspectorData.totalDiffStats().count > 0}>
                  <span class="mono diff-add-num">+{inspectorData.totalDiffStats().add}</span>
                  <span class="mono diff-del-num">-{inspectorData.totalDiffStats().del}</span>
                </Show>
                <Icon name="panel" size={14} />
              </button>
              <button
                type="button"
                class="icon-btn touch mobile-only"
                aria-label="会话选项"
                onClick={() => setSheet("controls")}
              >
                <Icon name="more" size={20} />
                <Show when={pendingPermissions().length > 0}>
                  <span class="badge-dot" aria-hidden="true" />
                </Show>
              </button>
            </Show>
          </header>
          {banners()}

          <Show
            when={view() === "chat"}
            fallback={
              <LazyPage name="设置" page={settingsPage}>
                {({ Settings }) => (
                  <fieldset
                    class="auth-controls"
                    disabled={!ready()}
                    data-region="settings"
                    title={!ready() ? "连接已断开，等待重新连接" : ""}
                  >
                    <Settings
                      section={settingsSection()}
                      onSection={setSettingsSection}
                      systemHealth={usage.systemHealth()}
                      providers={bootstrap.providers()}
                      chatgptAction={async (method, params = {}, refreshOnComplete = false) => {
                        const value = await client.call<Record<string, unknown>>(method, params);
                        if (
                          ["chatgpt.import", "chatgpt.switch", "chatgpt.delete"].includes(method) ||
                          (refreshOnComplete && value.login_state === "complete")
                        )
                          await bootstrap.refreshProviders();
                        return value;
                      }}
                      agyAction={(method, params = {}) => client.call<Record<string, unknown>>(method, params)}
                      onRecheck={async (id) => {
                        await client.call("provider.check", { provider_id: id });
                        await bootstrap.refreshProviders();
                      }}
                      onSaveProvider={async (provider) => {
                        await client.call("provider.save", { provider });
                        await bootstrap.refreshProviders();
                        const p = bootstrap.providers().find((x) => x.provider_id === provider.id);
                        return p
                          ? `已保存；检测：${p.available ? "可连通" : "不可用"}（${zhReason(p.reason, p.available)}），模型 ${p.models.length} 个`
                          : "已保存；尚未取得检测结果";
                      }}
                      tiers={state().tiers}
                      autoMakefun={bootstrap.autoMakefun()}
                      automations={inspectorData.automations()}
                      automationsLoading={inspectorData.autoLoading()}
                      automationsError={inspectorData.autoError()}
                      canSaveAutomation={inspectorData.capabilities.automationSave()}
                      canDeleteAutomation={inspectorData.capabilities.automationDelete()}
                      canRunAutomation={inspectorData.capabilities.automationRun()}
                      automationBusyAction={inspectorData.busyAction()}
                      defaultWorkspaceRoot={activeSession()?.workspacePath}
                      onRefreshAutomations={() => void inspectorData.refreshAutomations()}
                      onSaveAutomation={(input) => inspectorData.saveAutomation(input)}
                      onDeleteAutomation={(id) => void inspectorData.deleteAutomation(id)}
                      onRunAutomation={(id) => void inspectorData.runAutomation(id)}
                      ultraDefaultTiers={bootstrap.ultraDefaultTiers()}
                      onSaveUltraDefaultTiers={async (tiers) => {
                        await client.mutate("features.set", { scope: "machine", ultra_default_tiers: tiers });
                        bootstrap.setUltraDefaultTiers(tiers);
                      }}
                      availableModels={state().availableModels}
                      features={state().features}
                      activePreset={state().activePreset}
                      advertisedMethods={state().connection.advertisedMethods}
                      unsupportedMethods={state().connection.unsupportedMethods}
                      loadClaudeChannel={async () =>
                        (
                          await client.call<{ channel: import("./ClaudeChannelSettings.tsx").ClaudeChannel }>(
                            "claude.channel.get",
                            {},
                          )
                        ).channel
                      }
                      saveClaudeChannel={async (channel) => {
                        const saved = await client.call<{ channel: typeof channel }>("claude.channel.set", { channel });
                        void safeRpc(bootstrap.refreshProviders);
                        return saved.channel;
                      }}
                      loadCacheKeepalive={async () =>
                        (
                          await client.call<{ config: import("./cacheKeepaliveCore.ts").CacheKeepaliveConfig }>(
                            "cache.keepalive.get",
                            {},
                          )
                        ).config
                      }
                      saveCacheKeepalive={async (config) =>
                        (
                          await client.call<{ config: import("./cacheKeepaliveCore.ts").CacheKeepaliveConfig }>(
                            "cache.keepalive.set",
                            { config },
                          )
                        ).config
                      }
                      loadQuotaAutomation={async () =>
                        (
                          await client.call<{ config: import("./QuotaAutomationSettings.tsx").QuotaAutomationConfig }>(
                            "quota.automation.get",
                            {},
                          )
                        ).config
                      }
                      saveQuotaAutomation={async (config) =>
                        (
                          await client.call<{ config: import("./QuotaAutomationSettings.tsx").QuotaAutomationConfig }>(
                            "quota.automation.set",
                            { config },
                          )
                        ).config
                      }
                      loadMcp={async () => await client.call<import("./mcpCore.ts").McpStateResponse>("mcp.get", {})}
                      saveMcp={async (config) =>
                        await client.call<import("./mcpCore.ts").McpStateResponse>("mcp.set", { config })
                      }
                      reconnectMcp={async (server) =>
                        await client.call<import("./mcpCore.ts").McpStateResponse>(
                          "mcp.reconnect",
                          server ? { server } : {},
                        )
                      }
                      pool={state().availableModels}
                      listModels={async () => await client.listModels(undefined, true)}
                      setModelEnabled={async (providerId, modelId, enabled) => {
                        await client.setModelEnabled(providerId, modelId, enabled);
                        await bootstrap.refreshProviders();
                      }}
                      setProviderContextWindow={async (providerId, cw) => {
                        await client.setProviderContextWindow(providerId, cw);
                        await bootstrap.refreshProviders();
                        const sid = state().activeSessionId;
                        if (sid) {
                          const u = await client.usage(sid);
                          usage.applyUsage(u);
                        }
                      }}
                      setModelContextWindow={async (providerId, modelId, cw) => {
                        await client.setModelContextWindow(providerId, modelId, cw);
                        await bootstrap.refreshProviders();
                        const sid = state().activeSessionId;
                        if (sid) {
                          const u = await client.usage(sid);
                          usage.applyUsage(u);
                        }
                      }}
                      setModelMaxOutput={async (providerId, modelId, tokens) => {
                        await client.setModelMaxOutput(providerId, modelId, tokens);
                        await bootstrap.refreshProviders();
                      }}
                      globalMaxOutputTokens={bootstrap.globalMaxOutputTokens()}
                      setGlobalMaxOutput={async (tokens) => {
                        await client.mutate("features.set", { scope: "machine", default_max_output_tokens: tokens });
                        bootstrap.setGlobalMaxOutputTokens(tokens);
                        await bootstrap.refreshProviders();
                      }}
                      globalContextWindow={bootstrap.globalContextWindow()}
                      onSaveGlobalContextWindow={async (tokens) => {
                        await client.mutate("features.set", { scope: "machine", global_context_window: tokens });
                        bootstrap.setGlobalContextWindow(tokens ?? 256_000);
                        const sid = state().activeSessionId;
                        if (sid) void safeRpc(async () => usage.applyUsage(await client.usage(sid)));
                      }}
                      deleteProvider={async (providerId, force) => {
                        const r = await client.deleteProvider(providerId, force);
                        if (r.deleted) await bootstrap.refreshProviders();
                        return r;
                      }}
                      deleteDecisionKey={async (keyId) => {
                        const s = (await client.deleteDecisionKey(keyId)) as DecisionSettings;
                        bootstrap.setAutoConfig(s);
                        return s;
                      }}
                      loadDecision={async () => {
                        const s = await client.call<DecisionSettings>("decision.get", {});
                        bootstrap.setAutoConfig(s);
                        return s;
                      }}
                      saveDecision={async (config, api_key) => {
                        const s = await client.call<DecisionSettings>("decision.set", { config, api_key });
                        bootstrap.setAutoConfig(s);
                        return s;
                      }}
                      workspaceId={activeSession()?.workspaceId}
                      loadProjectTiers={
                        ready()
                          ? async (workspaceId) => {
                              const { project_tiers } = await client.call<{ project_tiers?: TierBindingInfo[] }>(
                                "tier.list",
                                { workspace_id: workspaceId },
                              );
                              if (!project_tiers) throw new Error("project tiers unavailable");
                              return project_tiers;
                            }
                          : undefined
                      }
                      onSaveTier={async (scope, binding, workspaceId) => {
                        await client.mutate("tier.set", buildTierSetParams(scope, binding, workspaceId));
                        if (scope === "machine")
                          dispatch({
                            type: "tiers.updated",
                            tiers: state().tiers.map((t) => (t.tier === binding.tier ? binding : t)),
                          });
                      }}
                      sessionExperiment={
                        activeSession()
                          ? {
                              id: activeSession()!.session_id,
                              title: activeSession()!.title,
                              editable:
                                ready() &&
                                !activeArchived() &&
                                !running() &&
                                !composer.sending() &&
                                (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("send"),
                            }
                          : undefined
                      }
                      loadSessionExperiment={async (id) =>
                        (
                          await client.call<{
                            features: {
                              enable_mistake_notes?: boolean;
                              enable_subagents?: boolean;
                              enable_claude_in_turn_handoff?: boolean;
                              enable_skeletal_handoff?: boolean;
                            };
                          }>("features.get", { scope: "session", id })
                        ).features
                      }
                      saveSessionExperiment={async (id, patch) => {
                        await client.mutate("features.set", { scope: "session", id, patch });
                      }}
                      onSaveFeatures={async (req, next) => {
                        if (req.kind === "preset")
                          await client.mutate(
                            "features.set",
                            { scope: "machine", preset: req.preset },
                            { dedupeKey: `features.set:preset:${req.preset}` },
                          );
                        else await client.mutate("features.set", { scope: "machine", patch: req.patch });
                        dispatch(
                          req.kind === "preset"
                            ? { type: "features.updated", features: next, activePreset: req.preset }
                            : { type: "features.updated", features: next },
                        );
                      }}
                      onDirtyChange={setSettingsDirty}
                      devices={{
                        connected: state().connection.status === "connected",
                        createPair,
                        listDevices,
                        revokeDevice,
                        onNotice: (message) => dispatch({ type: "notice.push", message }),
                        canManage: canManage(),
                        deviceId: state().connection.device?.id,
                        scopes: state().connection.device?.scopes ?? authSession()?.scopes ?? [],
                      }}
                      localDrafts={
                        ready()
                          ? {
                              enabled: composerDrafts.localEnabled(),
                              set: (enabled) => composerDrafts.enableLocal(enabled),
                            }
                          : undefined
                      }
                      logout={
                        authSession() ? <LogoutButton ready={ready()} onLogout={logoutFromSettings} /> : undefined
                      }
                    />
                  </fieldset>
                )}
              </LazyPage>
            }
          >
            <div class="chat-area">
              <div class={`chat-col${!activeSession() ? " is-home" : ""}`}>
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
                            onCloseFind={() => setFinding(false)}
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
                              state().features.enable_turn_quota !== false &&
                              activeSession()?.turnQuotaEnabled !== false
                            }
                            live={liveBlockList()}
                            loading={bootstrap.historyLoading()}
                            noProvider={
                              ready() &&
                              bootstrap.catalogState() === "loaded" &&
                              !bootstrap
                                .providers()
                                .some((p) => ["checking", "unknown"].includes(providerAvailability(p))) &&
                              !state().tiers.some((t) => bootstrap.tierReady(t.tier))
                            }
                            waiting={waiting()}
                            idleNote={idleBackgroundNote(running(), subagents.runningSubagents())}
                            unsupported={isUnsupported}
                            onConfigure={() => openSettings("providers")}
                            onPin={(id, pinned) => void sessionCrud.handleTogglePin("message", id, pinned)}
                            onFork={(msg) =>
                              void sessionCrud.handleForkSession(msg.seq, msg.seq ? `#${msg.seq}` : undefined)
                            }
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
                                {backgroundJobState(String(job.state))}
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
                <div class="composer-dock col">
                  <Show when={canUndoRevert()}>
                    <div class="revert-undo" role="status">
                      <span>已回退对话上下文，发送下一条消息前可以撤销。</span>
                      <button
                        type="button"
                        class="btn-secondary"
                        disabled={!ready() || reverting()}
                        onClick={() => void handleUndoRevert()}
                      >
                        {reverting() ? "撤销中…" : "撤销回退"}
                      </button>
                    </div>
                  </Show>
                  <Composer
                    approval={approvals()}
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
                    stopping={composer.stopping()}
                    stopUnsupported={isUnsupported("turn.interrupt")}
                    onStop={() => void composer.handleStopRun()}
                    ultra={
                      activeSession()
                        ? {
                            enabled: activeSession()?.ultra === true,
                            disabled: !ready() || sessionCrud.updatingSession() || isUnsupported("session.update"),
                            onToggle: () => void sessionCrud.changeSession({ ultra: activeSession()?.ultra !== true }),
                          }
                        : undefined
                    }
                    left={
                      <Show when={activeSession()}>
                        <PermissionTag
                          policyId={activeSession()?.policyId}
                          disabled={!ready() || sessionCrud.updatingSession()}
                          onPolicy={controlsProps().onPolicy}
                        />
                      </Show>
                    }
                    right={
                      <Show when={activeSession()}>
                        <ModelThinkingPill {...pillProps()} />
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
                            provider_id: sessionCrud.currentTarget().provider_id,
                            model_id: sessionCrud.currentTarget().model_id,
                            observed_at_ms: 0,
                          }
                        }
                        onClick={() => openInspectorTab("context")}
                      />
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
                          routeKind={
                            bootstrap.catalogState() === "loaded" && !targetInvalid()
                              ? bootstrap.providerStatus(sessionCrud.currentTarget().provider_id)?.kind
                              : undefined
                          }
                          canManage={
                            canManage() &&
                            (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("send")
                          }
                          canEdit={
                            canManage() &&
                            !activeArchived() &&
                            !running() &&
                            !composer.sending() &&
                            !isUnsupported("session.update")
                          }
                          load={() => client.call("session.get", { session_id: sid })}
                          save={async (expected_seq, text) => {
                            const out = await client.mutate<{ seq: string }>("session.update", {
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
                        title="打开子代理面板（Ctrl+J）"
                        onClick={toggleSubagentList}
                      >
                        {subagents.runningSubagents() > 0
                          ? `${subagents.runningSubagents()} 个子代理运行中`
                          : `${subagents.subagentCount()} 个子代理`}
                      </button>
                    </Show>
                    <span class="spacer" />
                    <Show when={expiringQuota()}>{(ex) => <QuotaExpiry expiring={ex()} nowMs={usage.nowMs()} />}</Show>
                    <button type="button" class="status-link mobile-only" onClick={() => setSheet("quota")}>
                      额度
                    </button>
                  </div>
                </div>
              </div>
              <WorkbenchInspector
                open={inspectorOpenPref()}
                docked={docked()}
                tab={inspectorTabPref()}
                onTab={(tab) => openInspectorTab(tab)}
                onClose={() => {
                  setInspectorOpenPref(false);
                  if (panelView()) panelNav.close();
                }}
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
                cacheMs={usage.promptCacheState().remainingMs}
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
                canCancelJob={inspectorData.capabilities.jobCancel()}
                onCancelJob={(id) => void inspectorData.cancelJob(id)}
                canControlDaemon={inspectorData.capabilities.daemonControl()}
                onControlDaemon={(dm, act) => void inspectorData.controlDaemon(dm, act)}
                subagentCount={subagents.subagentCount()}
                runningSubagents={subagents.runningSubagents()}
                showingAgentDetail={panelView()?.kind === "agent" && !!subagents.childView()?.id}
                agentDetailTitle={panelAgent()?.name || "子代理"}
                onBackFromAgentDetail={() => panelNav.back()}
                subagentView={
                  <Show
                    when={panelView()?.kind === "agent" && subagents.childView()?.id}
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
                    <Show when={subagents.childView()?.id} keyed>
                      {(id) => (
                        <SubagentDetail
                          view={subagents.childView()!}
                          item={subagents.activeSubagents().find((child) => child.child_id === id)}
                          tab={subagents.childTab()}
                          now={subagents.subagentListNow()}
                          onTab={subagents.switchChildTab}
                          onScroll={subagents.childScrolled}
                          showLatest={subagents.childHasNew()}
                          onLatest={subagents.scrollChildBottom}
                          onShowAll={() => panelNav.back()}
                          readTool={loadChildToolContent}
                          readMessage={loadChildMessageContent}
                          footer={(isRunningChild) => (
                            <>
                              <Show
                                when={
                                  isRunningChild &&
                                  subagents.childView()?.parentId &&
                                  !isUnsupported("session.subagent_stop")
                                }
                              >
                                <button
                                  type="button"
                                  class="btn-danger-ghost btn-sm"
                                  disabled={!ready() || subagents.stoppingChild() === id}
                                  onClick={() =>
                                    void subagents.stopChildSession(subagents.childView()!.parentId!, id as string)
                                  }
                                >
                                  停止子代理
                                </button>
                              </Show>
                              <button
                                type="button"
                                class="btn-secondary btn-sm"
                                disabled={subagents.childView()?.loading}
                                onClick={() =>
                                  void subagents.openChildSession(id as string, subagents.childView()?.parentId)
                                }
                              >
                                刷新
                              </button>
                            </>
                          )}
                        />
                      )}
                    </Show>
                  </Show>
                }
                ledgerCount={ledgerCount()}
                canUpdateLedger={inspectorData.capabilities.ledgerUpdate()}
                onAddLedgerNote={(kind, content, pin) => inspectorData.addLedgerNote(kind, content, pin)}
                ledgerView={ledgerPanel()}
                automations={inspectorData.automations()}
                autoLoading={inspectorData.autoLoading()}
                autoError={inspectorData.autoError()}
                canSaveAutomation={inspectorData.capabilities.automationSave()}
                canDeleteAutomation={inspectorData.capabilities.automationDelete()}
                canRunAutomation={inspectorData.capabilities.automationRun()}
                onRefreshAutomations={() => void inspectorData.refreshAutomations()}
                onSaveAutomation={(input) => inspectorData.saveAutomation(input)}
                onDeleteAutomation={(id) => void inspectorData.deleteAutomation(id)}
                onRunAutomation={(id) => void inspectorData.runAutomation(id)}
                onOpenAutomationSettings={() => openSettings("decision")}
                busyAction={inspectorData.busyAction()}
              />
            </div>
          </Show>

          <nav class="bottom-nav" aria-label="主导航">
            <button
              type="button"
              class="bottom-nav-item"
              aria-current={view() === "chat" && !sheet() && !inspectorOpenPref() ? "page" : undefined}
              onClick={() => {
                if (view() === "settings") {
                  if (!leaveSettings()) return;
                }
                setSheet(null);
                setInspectorOpenPref(false);
                if (panelView()) panelNav.close();
              }}
            >
              <Icon name="chat" size={19} />
              <span>对话</span>
            </button>
            <button
              type="button"
              class="bottom-nav-item"
              aria-current={sheet() === "sessions" ? "page" : undefined}
              onClick={() => setSheet(sheet() === "sessions" ? null : "sessions")}
            >
              <Icon name="menu" size={19} />
              <span>会话</span>
            </button>
            <Show
              when={subagents.subagentCount() > 0}
              fallback={
                <button
                  type="button"
                  class="bottom-nav-item"
                  disabled={view() !== "chat"}
                  aria-current={inspectorOpenPref() ? "page" : undefined}
                  onClick={() => {
                    setSheet(null);
                    toggleLedger();
                  }}
                >
                  <Icon name="ledger" size={19} />
                  <span>检查器</span>
                  <Show when={ledgerCount() > 0}>
                    <span class="bottom-nav-count">{ledgerCount()}</span>
                  </Show>
                </button>
              }
            >
              <button
                type="button"
                class="bottom-nav-item"
                disabled={view() !== "chat"}
                aria-current={inspectorOpenPref() && inspectorTabPref() === "agents" ? "page" : undefined}
                onClick={() => {
                  setSheet(null);
                  toggleSubagentList();
                }}
              >
                <Icon name="agents" size={19} />
                <span>子代理</span>
                <Show when={subagents.runningSubagents() > 0}>
                  <span class="bottom-nav-count is-live">{subagents.runningSubagents()}</span>
                </Show>
              </button>
            </Show>
            <button
              type="button"
              class="bottom-nav-item"
              aria-current={view() === "settings" ? "page" : undefined}
              onClick={() => (view() === "settings" ? void leaveSettings() : openSettings())}
            >
              <Icon name="gear" size={19} />
              <span>设置</span>
            </button>
          </nav>

          <Show when={sheet() === "sessions"}>
            <Sheet title="会话" onClose={() => setSheet(null)}>
              {sessionPanel()}
              {globalActions()}
            </Sheet>
          </Show>
          <Show when={sheet() === "controls"}>
            <Sheet title="会话选项" onClose={() => setSheet(null)}>
              <SessionControls layout="sheet" {...controlsProps()} />
              <div class="sheet-row">
                <span class="sheet-k">当前回合</span>
                <div class="sheet-v">{stopButton("touch")}</div>
              </div>
              <Show when={subagents.subagentCount() > 0}>
                <button
                  type="button"
                  class="sheet-row link"
                  onClick={() => {
                    setSheet(null);
                    openSubagentList();
                  }}
                >
                  <span class="sheet-k">子代理</span>
                  <span class="sheet-v muted">
                    {subagents.runningSubagents()} 个运行中 · 共 {subagents.subagentCount()} 个{" "}
                    <Icon name="chevron" size={15} />
                  </span>
                </button>
              </Show>
              <button
                type="button"
                class="sheet-row link"
                onClick={() => {
                  setSheet(null);
                  openInspectorTab("ledger");
                }}
              >
                <span class="sheet-k">账本</span>
                <span class="sheet-v muted">
                  {ledgerCount()} 项 <Icon name="chevron" size={15} />
                </span>
              </button>
              <button type="button" class="sheet-row link" onClick={() => setSheet("quota")}>
                <span class="sheet-k">额度与缓存</span>
                <span class="sheet-v muted">
                  {connectionLabel(state().connection.status)} <Icon name="chevron" size={15} />
                </span>
              </button>
              <Show when={activeSession()}>
                <details class="sheet-details">
                  <summary>会话详情</summary>
                  <div class="quota-details">
                    <For each={titleDetails()}>
                      {([k, v]) => (
                        <div class="kv">
                          <span>{k}</span>
                          <b class="kv-v wrap">{v}</b>
                        </div>
                      )}
                    </For>
                  </div>
                </details>
              </Show>
            </Sheet>
          </Show>
          <Show when={sheet() === "quota"}>
            <Sheet title="额度与缓存" onBack={() => setSheet("controls")} onClose={() => setSheet(null)}>
              <QuotaDetails {...quotaProps()} />
            </Sheet>
          </Show>
        </fieldset>

        <Show when={fileDragging()}>
          <div class="drop-overlay" aria-hidden="true">
            <div class="drop-card">
              <Icon name="plus" size={20} />
              <span>松开即可添加为附件</span>
            </div>
          </div>
        </Show>
        <Show when={shownReceipt()} keyed>
          {(shown) => (
            <RunReceiptDialog
              sessionId={shown.sessionId}
              runId={shown.runId}
              client={client}
              onClose={() => setShownReceipt(undefined)}
            />
          )}
        </Show>
        <Show when={approvalInboxOpen()}>
          <ApprovalInbox
            client={client}
            ready={ready()}
            onOpen={openInboxSession}
            onClose={() => setApprovalInboxOpen(false)}
          />
        </Show>
        <Show when={authSession() && !ready() && running()}>
          <div class="reconnect-stop" role="group" aria-label="断线停止">
            <span>消息连接正在恢复，仍可停止当前回合</span>
            {stopButton("", true)}
          </div>
        </Show>
        <Show when={historySearchSession()} keyed>
          {(sid) => (
            <HistorySearchDialog
              sessionId={sid}
              sessions={[...activeSessions(), ...archivedSessions()].map(({ session_id, title }) => ({
                session_id,
                title,
              }))}
              client={client}
              onClose={() => setHistorySearchSession(null)}
              onJump={(hit) => jumpToHistoryHit(sid, hit)}
            />
          )}
        </Show>

        <CommandPalette open={cmdOpen()} items={commandItems()} onClose={() => setCmdOpen(false)} />

        <CreateSessionDialog
          open={sessionCrud.createModalOpen()}
          creating={sessionCrud.creating()}
          title={sessionCrud.createTitle()}
          onTitle={sessionCrud.setCreateTitle}
          wsMode={sessionCrud.createWsMode()}
          onWsMode={sessionCrud.setCreateWsMode}
          wsSelected={sessionCrud.createWsSelected()}
          onWsSelected={sessionCrud.setCreateWsSelected}
          wsCustom={sessionCrud.createWsCustom()}
          onWsCustom={sessionCrud.setCreateWsCustom}
          workspaces={state().workspaces}
          ultra={sessionCrud.createUltra()}
          onUltra={sessionCrud.setCreateUltra}
          error={sessionCrud.createError()}
          onClearError={() => sessionCrud.setCreateError("")}
          onClose={() => sessionCrud.setCreateModalOpen(false)}
          onSubmit={(e) => void sessionCrud.handleConfirmCreateSession(e)}
        />

        <DeleteSessionDialog
          target={sessionCrud.deleteTarget()}
          deleting={sessionCrud.deletingSession()}
          onClose={() => sessionCrud.setDeleteTarget(null)}
          onConfirm={() => void sessionCrud.confirmDeleteSession()}
        />

        <RenameSessionDialog
          open={!!sessionCrud.renameTarget()}
          text={sessionCrud.renameText()}
          renaming={sessionCrud.renaming()}
          onText={sessionCrud.setRenameText}
          onClose={() => sessionCrud.setRenameTarget(null)}
          onSubmit={(e) => void sessionCrud.confirmRename(e)}
        />

        <RevertDialog />
      </div>
    </Show>
  );
}

export default App;
