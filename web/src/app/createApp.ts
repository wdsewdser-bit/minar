import { createEffect, createMemo, createSignal, onCleanup, onMount, untrack } from "solid-js";
import { createApprovalBadge } from "../features/approvals/createApprovalBadge.ts";
import { setChatImagePreviewOn } from "../features/attachments/ChatImagePreview.tsx";
import { createAuth } from "../features/auth/createAuth.ts";
import { isLanEntry, watchLoginFragments } from "../features/auth/pairing.ts";
import { createAutomations } from "../features/automations/createAutomations.ts";
import { ComposerDrafts } from "../features/composer/composerDrafts.ts";
import { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { FirstSession } from "../features/composer/firstSession.ts";
import { createInspectorData } from "../features/inspector/createInspectorData.ts";
import { createLedgerReader } from "../features/ledger/createLedger.ts";
import { createRevert } from "../features/revert/createRevert.tsx";
import { createSessionCrud } from "../features/sessions/createSessionCrud.ts";
import type { SessionFilter } from "../features/sessions/sessionFilter.ts";
import { createDecisionWarmer } from "../features/settings/cards/decision.ts";
import { createSubagentSync } from "../features/subagents/createSubagentSync.ts";
import { getSessionTimelineProjection } from "../features/timeline/projection.ts";
import { type InputWithdrawal, withdrawInput } from "../features/timeline/withdrawInput.ts";
import { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import { latestChatGptFast, selectExpiringQuotaWindow } from "../features/usage/usage.ts";
import { hasActiveModal } from "../lib/modalStack.ts";
import { applyTheme, inspectorOpenPref, inspectorTabPref } from "../lib/prefs.ts";
import { visibleTimer } from "../lib/visibility.ts";
import { createCan } from "../rpc/can.ts";
import { createSafeRpc } from "../rpc/safeRpc.ts";
import type { InboxSession } from "../rpc/wire.ts";
import { SessionRevisions } from "../state/revisions.ts";
import { backgroundJobsFromEvents, isMethodUnsupported, partitionSessions } from "../state/selectors.ts";
import { createAppStore, createLogMemo } from "../state/store.ts";
import type { SessionView, TurnUsageSummary } from "../types.ts";
import { nextUnreadCount } from "./awayNotify.ts";
import { createBuildReload } from "./createBuildReload.ts";
import { createConnection } from "./createConnection.ts";
import { createContentReaders } from "./createContentReaders.ts";
import { createFileDrop } from "./createFileDrop.ts";
import { createNavigation } from "./createNavigation.ts";
import { createNotificationHandler } from "./createNotificationHandler.ts";
import { createRpcBootstrap } from "./createRpcBootstrap.ts";
import { createRunStatus } from "./createRunStatus.ts";
import { createSessionControls } from "./createSessionControls.ts";
import { createShortcuts } from "./createShortcuts.ts";
import { createTimeline } from "./createTimeline.ts";
import { createUnreadTitle } from "./createUnreadTitle.ts";

/** Makes the store, the connection and every controller of the page, and joins them. Called once, by App. */
export function createApp() {
  const { state, dispatch } = createAppStore();
  createEffect(() => setChatImagePreviewOn(state().features.enable_chat_image_preview !== false));
  const [composerFocused, setComposerFocused] = createSignal(false);
  const [sessionFilter, setSessionFilter] = createSignal<SessionFilter>("active");
  const [actionFeedback, setActionFeedback] = createSignal("");
  createEffect(() => {
    const message = actionFeedback();
    if (!message) return;
    const timer = setTimeout(() => setActionFeedback((prev) => (prev === message ? "" : prev)), 8000);
    onCleanup(() => clearTimeout(timer));
  });

  const navigation = createNavigation({ subagents: () => subagents });
  const {
    agentsTabOpen,
    leaveSettings,
    ledgerOpen,
    openSettings,
    setCmdOpen,
    setSettingsDirty,
    setSheet,
    settingsDirty,
    view,
  } = navigation;

  const composerDrafts = new ComposerDrafts();
  const firstSession = new FirstSession();
  const sessionRevisions = new SessionRevisions();
  let draftOwner: string | undefined;
  const unread = createUnreadTitle();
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

  /** Nothing on the page would be lost by a reload. */
  const idle = () =>
    !(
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
    );
  const build = createBuildReload(idle);

  const connecting = createConnection({
    state,
    dispatch,
    safeRpc,
    build,
    onNotification: createNotificationHandler({
      state,
      dispatch,
      safeRpc,
      unread,
      setActionFeedback,
      agentsTabOpen,
      openSession: (sessionId) => openSession(sessionId),
      forgetSession: (sessionId) => {
        composerDrafts.forget(sessionId);
        purgeSessionCaches(sessionId);
      },
      onLoginRevoked: () => {
        auth.setAuthSession(null);
        dispatch({ type: "notice.push", message: "设备已被撤销或已过期，请重新配对" });
      },
      later: () => ({ client, composer, subagents, usage, refreshProviders: bootstrap.refreshProviders }),
    }),
    openDrafts: (logEpoch, deviceId) => {
      const scope = JSON.stringify([logEpoch, deviceId]);
      if (draftOwner && draftOwner !== scope) clearDraftOwner();
      draftOwner = scope;
      let storage: Storage | undefined;
      try {
        storage = globalThis.localStorage;
      } catch {
        /* Disabled by the browser. */
      }
      composerDrafts.bind(storage, logEpoch, deviceId, setActionFeedback);
    },
    later: () => ({ bootstrap, usage, keepHome: composer.keepHome }),
  });
  const { client, connectAndBootstrap, forgetBootstrap, recoveryPaused, refreshSessionDirectory } = connecting;

  const warmDecision = createDecisionWarmer(() => client.call("decision.warm"));

  const auth = createAuth({
    client,
    connectAndBootstrap,
    resetBootstrap: forgetBootstrap,
    openDevices: () => openSettings("devices"),
    setSettingsDirty,
    setActionFeedback,
  });
  const { authSession, pairWith, readLogin, refreshLogin, retryLogin, setPairError } = auth;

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
  const connection = createMemo(() => state().connection);
  const scopes = createMemo(() => connection().device?.scopes ?? authSession()?.scopes ?? []);
  const canManage = createMemo(() => scopes().includes("manage"));
  const can = createCan(connection, scopes);
  const liveBlockList = createMemo(() => {
    const s = activeSession();
    return s ? Object.values(s.liveBlocks) : [];
  });
  const isUnsupported = (method: string) =>
    isMethodUnsupported(connection().advertisedMethods, connection().unsupportedMethods, method);

  const timeline = createTimeline({
    activeSessionId,
    view,
    ready,
    isUnsupported,
    loadOlderHistory: () => void bootstrap.loadOlderHistory(),
  });
  const { historySearchAvailable, openFind, openHistorySearch, timelineContainer } = timeline;

  const bootstrap = createRpcBootstrap({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    activeSession,
    timelineContainer,
  });

  const sessionCrud = createSessionCrud({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    can,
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

  const usage = createUsagePolling({
    client,
    safeRpc,
    state,
    dispatch,
    ready,
    can,
    running,
    activeSession,
    activeEvents,
    currentTarget: sessionCrud.currentTarget,
  });

  const composer = createComposerSubmit({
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

  const subagents = createSubagentSync({
    client,
    safeRpc,
    state,
    ready,
    activeSession,
    activeSessionId,
    activeEvents,
    activeRunId,
    agentsTabOpen,
  });

  const readers = createContentReaders({ client, safeRpc, state, dispatch, setChildView: subagents.setChildView });
  const { fullMessageText } = readers;

  const revert = createRevert({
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
    running: () => running(),
    isUnsupported: (method) => isUnsupported(method),
    fullMessageText,
    composerText: composer.composerText,
    setComposerText: composer.setComposerText,
    setActionFeedback,
  });

  const [shownReceipt, setShownReceipt] = createSignal<{ sessionId: string; runId: string }>();
  const canReadReceipt = createMemo(() => ready() && can("usage.receipt"));
  createEffect(() => {
    const shown = shownReceipt();
    if (shown && (!canReadReceipt() || shown.sessionId !== activeSessionId() || view() !== "chat"))
      setShownReceipt(undefined);
  });
  const openReceipt = (sessionId: string, runId: string) => {
    if (canReadReceipt() && sessionId === activeSessionId()) setShownReceipt({ sessionId, runId });
  };

  const queueWithdrawalEnabled = createMemo(() => ready() && !activeArchived() && can("input.cancel", "send"));
  const cancelQueuedInput = async (sessionId: string, inputId: string): Promise<InputWithdrawal> =>
    queueWithdrawalEnabled() && sessionId === activeSessionId()
      ? withdrawInput(client, sessionId, inputId)
      : "unconfirmed";

  const currentHostname = () => (typeof window !== "undefined" ? window.location.hostname : "127.0.0.1");
  const showLogin = () => isLanEntry(currentHostname()) && !authSession() && state().connection.status !== "connected";
  const pinUnsupported = () => isUnsupported("pin.toggle");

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

    const fragments = watchLoginFragments(window, pairWith, async () => {
      setPairError("链接已失效：配对链接已过期或已被使用");
      return readLogin();
    });
    const authTimer = visibleTimer(() => void refreshLogin(), 12 * 60 * 60 * 1000);
    const wake = () => {
      client.wake();
      retryLogin();
    };
    const visible = () => {
      if (document.visibilityState === "visible" || !document.hidden) {
        unread.set(nextUnreadCount(unread.count(), { hidden: false, decision: null }));
        wake();
      } else composerDrafts.flush();
    };
    document.addEventListener("visibilitychange", visible);
    window.addEventListener("pagehide", composerDrafts.flush);
    window.addEventListener("online", wake);

    onCleanup(() => {
      client.disconnect();
      media?.removeEventListener("change", onScheme);
      window.removeEventListener("beforeunload", beforeUnload);
      fragments.dispose();
      authTimer();
      document.removeEventListener("visibilitychange", visible);
      window.removeEventListener("pagehide", composerDrafts.flush);
      window.removeEventListener("online", wake);
    });

    if (!(await fragments.initial)) void refreshLogin();
  });
  createShortcuts({
    view,
    ready,
    activeSessionId,
    openFind,
    historySearchAvailable,
    openHistorySearch,
    blocked: () => showLogin() || hasActiveModal() || sessionCrud.createModalOpen(),
    openCreateModal: sessionCrud.openCreateModal,
    togglePalette: () => setCmdOpen((open) => !open),
  });
  const fileDragging = createFileDrop({
    accepts: () => view() === "chat" && !!authSession() && !hasActiveModal() && !sessionCrud.createModalOpen(),
    onFiles: composer.attachmentDrafts.add,
  });

  let lastPending = 0;
  createEffect(() => {
    const n = pendingPermissions().length;
    if (n > lastPending) setSheet((s) => (s === "controls" || s === "sessions" || s === "quota" ? null : s));
    lastPending = n;
  });

  const selectSession = (sess: SessionView) => {
    bootstrap.setOpenedArchive(sess.archived ? sess.session_id : null);
    if (state().activeSessionId !== sess.session_id) setActionFeedback("");
    dispatch({ type: "session.select", sessionId: sess.session_id });
    setSheet(null);
  };

  const [approvalInboxOpen, setApprovalInboxOpen] = createSignal(false);
  const approvalInboxSupported = () => can("permission.inbox", "read", "approve");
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
    if (!session) return;
    leaveSettings(() => {
      selectSession(session);
      subagents.closeChildSession();
      setApprovalInboxOpen(false);
    });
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

  const runStatus = createRunStatus({
    state,
    ready,
    running,
    recoveryPaused,
    actionFeedback,
    activeSession,
    activeSessionId,
    activeRunId,
    activeEvents,
    liveBlockList,
    pendingPermissions,
    composer,
    bootstrap,
    currentTarget: sessionCrud.currentTarget,
    runningSubagents: subagents.runningSubagents,
    nowMs: usage.nowMs,
  });
  const sessionControls = createSessionControls({
    client,
    safeRpc,
    state,
    ready,
    running,
    activeSession,
    bootstrap,
    sessionCrud,
    composer,
    openSettings,
    currentProvider: usage.currentProvider,
  });

  const currentWindow = createMemo(() => getSessionTimelineProjection(activeEvents()).window);
  const completedRunUsage = createMemo(() => {
    let last: TurnUsageSummary | undefined;
    for (const u of getSessionTimelineProjection(activeEvents()).turnUsages.values()) last = u;
    return last;
  });
  const liveActiveTurnUsage = createMemo(() => (running() ? (usage.activeTurnUsage() ?? undefined) : undefined));
  const lastRunUsage = createMemo(() => liveActiveTurnUsage() ?? completedRunUsage());

  const quotaOrder = ["agy:gemini", "claude:weekly", "gpt:subscription"];
  const quotaProps = createMemo(() => {
    return {
      current:
        running() || usage.currentProvider()?.provider_id === sessionCrud.currentTarget().provider_id
          ? usage.currentProvider()
          : null,
      order: quotaOrder,
      chatGptFast: latestChatGptFast(activeEvents()),
      buckets: state().quotaBuckets,
      cacheState: usage.promptCacheState(),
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
    can,
    setActionFeedback,
  });
  const automations = createAutomations({
    client,
    safeRpc,
    ready,
    inspectorOpen: inspectorOpenPref,
    can,
    feedback: setActionFeedback,
    onRun: () => void refreshSessionDirectory(false),
  });

  const recheckProvider = async (id: string) => {
    await client.call("provider.check", { provider_id: id });
    await bootstrap.refreshProviders();
  };

  const ledgerCount = () => (activeSession()?.pinnedItems.length ?? 0) + (activeSession()?.ledgerNotes.length ?? 0);

  return {
    ...navigation,
    ...connecting,
    ...auth,
    ...timeline,
    ...readers,
    ...revert,
    ...runStatus,
    ...sessionControls,
    actionFeedback,
    activeArchived,
    activeEvents,
    activeSession,
    activeSessionId,
    activeSessions,
    approvalInboxOpen,
    approvalInboxSupported,
    archivedSessions,
    automations,
    blockedSendMessage,
    bootstrap,
    build,
    can,
    canManage,
    canReadReceipt,
    cancelQueuedInput,
    composer,
    composerDrafts,
    composerFocused,
    currentHostname,
    currentWindow,
    dispatch,
    expiringQuota,
    fileDragging,
    inspectorData,
    isUnsupported,
    lastRunUsage,
    ledgerCount,
    liveActiveTurnUsage,
    liveBlockList,
    openInboxSession,
    openReceipt,
    partitionedSessions,
    pendingBadge,
    pendingPermissions,
    pinUnsupported,
    queueWithdrawalEnabled,
    quotaProps,
    ready,
    recheckProvider,
    refreshTower,
    running,
    runningBackgroundJobs,
    safeRpc,
    scopes,
    selectSession,
    sessionCrud,
    sessionFilter,
    sessionRevisions,
    setActionFeedback,
    setApprovalInboxOpen,
    setComposerFocused,
    setSessionFilter,
    setShownReceipt,
    showLogin,
    shownReceipt,
    state,
    subagents,
    tower,
    towerBusy,
    usage,
    warmDecision,
  };
}
