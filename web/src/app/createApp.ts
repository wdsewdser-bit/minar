import { createEffect, createMemo, createSignal } from "solid-js";
import { createApprovalInbox } from "../features/approvals/createApprovalInbox.ts";
import { createPermissionReplies } from "../features/approvals/createPermissionReplies.ts";
import { setChatImagePreviewOn } from "../features/attachments/gallery.ts";
import { createAuth } from "../features/auth/createAuth.ts";
import { isLanEntry } from "../features/auth/pairing.ts";
import { createAutomations } from "../features/automations/createAutomations.ts";
import { ComposerDrafts } from "../features/composer/composerDrafts.ts";
import { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { createDraftOwner } from "../features/composer/createDraftOwner.ts";
import { FirstSession } from "../features/composer/firstSession.ts";
import { createInspectorData } from "../features/inspector/createInspectorData.ts";
import { createLedgerReader } from "../features/ledger/createLedger.ts";
import { createRevert } from "../features/revert/createRevert.ts";
import { createRunReceipt } from "../features/runs/createRunReceipt.ts";
import { createRunStop } from "../features/runs/createRunStop.ts";
import { createNewSession } from "../features/sessions/createNewSession.ts";
import { createSessionActions } from "../features/sessions/createSessionActions.ts";
import { createSessionChoice } from "../features/sessions/createSessionChoice.ts";
import { createSessionDeletion } from "../features/sessions/createSessionDeletion.ts";
import { createSessionRename } from "../features/sessions/createSessionRename.ts";
import type { SessionFilter } from "../features/sessions/sessionFilter.ts";
import { sessionUpdater } from "../features/sessions/sessionUpdate.ts";
import { createDecisionWarmer } from "../features/settings/cards/decision.ts";
import { createSubagentSync } from "../features/subagents/createSubagentSync.ts";
import { type InputWithdrawal, withdrawInput } from "../features/timeline/withdrawInput.ts";
import { createPromptCache } from "../features/usage/createPromptCache.ts";
import { createSystemHealth } from "../features/usage/createSystemHealth.ts";
import { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import { t } from "../i18n/translate.ts";
import { hasActiveModal } from "../lib/modalStack.ts";
import { inspectorOpenPref, inspectorTabPref } from "../lib/prefs.ts";
import { createSafeRpc } from "../rpc/safeRpc.ts";
import { SessionRevisions } from "../state/revisions.ts";
import { createAppStore } from "../state/store.ts";
import { createAccess } from "./createAccess.ts";
import { createActionFeedback } from "./createActionFeedback.ts";
import { createActiveSession } from "./createActiveSession.ts";
import { createBuildReload } from "./createBuildReload.ts";
import { createConnection } from "./createConnection.ts";
import { createContentReaders } from "./createContentReaders.ts";
import { createFileDrop } from "./createFileDrop.ts";
import { createNavigation } from "./createNavigation.ts";
import { createNotificationHandler } from "./createNotificationHandler.ts";
import { createPageLifecycle } from "./createPageLifecycle.ts";
import { createQuotaView } from "./createQuotaView.ts";
import { createRpcBootstrap } from "./createRpcBootstrap.ts";
import { createRunStatus } from "./createRunStatus.ts";
import { createSessionControls } from "./createSessionControls.ts";
import { createSessionOpener } from "./createSessionOpener.ts";
import { createShortcuts } from "./createShortcuts.ts";
import { createTimeline } from "./createTimeline.ts";
import { createUnreadTitle } from "./createUnreadTitle.ts";

/** Makes the store, the connection and every controller of the page, and joins them. Called once, by App. */
export function createApp() {
  const { state, dispatch } = createAppStore();
  createEffect(() => setChatImagePreviewOn(state().features.enable_chat_image_preview !== false));
  const [composerFocused, setComposerFocused] = createSignal(false);
  const [sessionFilter, setSessionFilter] = createSignal<SessionFilter>("active");
  const { actionFeedback, setActionFeedback } = createActionFeedback();
  const opened = createActiveSession(state);
  const { activeArchived, activeSessionId, pendingPermissions, running } = opened;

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
  const unread = createUnreadTitle();
  const safeRpc = createSafeRpc(dispatch);
  const purgeSessionCaches = (sid: string) => {
    subagents.purgeSubagentCaches(sid);
    usage.forgetSession(sid);
    promptCache.forgetSession(sid);
    choice.purgeChoiceCache(sid);
    composer.purgeSessionSendState(sid);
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
      composer.hasPendingSends() ||
      newSession.creating() ||
      running() ||
      pendingPermissions().length ||
      Object.values(permissionReplies.submittingPermissions()).some(Boolean) ||
      choice.updatingSession() ||
      runStop.stopInFlight()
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
        dispatch({ type: "notice.push", message: t("This device was removed or has expired. Pair it again") });
      },
      later: () => ({
        client,
        composer,
        subagents,
        readUsageSoon: usage.readSoon,
        noteStreamActivity: promptCache.noteStreamActivity,
        refreshProviders: bootstrap.refreshProviders,
      }),
    }),
    openDrafts: (logEpoch, deviceId) => draftOwner.open(logEpoch, deviceId),
    later: () => ({ bootstrap, usage, keepHome: composer.keepHome }),
  });
  const { client, connectAndBootstrap, forgetBootstrap, recoveryPaused } = connecting;
  const refreshSessionDirectory = () => connecting.refreshSessionDirectory(false);

  const warmDecision = createDecisionWarmer(() => client.call("decision.warm"));

  const auth = createAuth({
    client,
    connectAndBootstrap,
    resetBootstrap: forgetBootstrap,
    openDevices: () => openSettings("devices"),
    setSettingsDirty,
    setActionFeedback,
  });
  const { authSession } = auth;
  const access = createAccess(state, authSession);
  const { can, isUnsupported, ready } = access;
  /** What the controllers read of the page and of the open session. Each of them declares the part that it uses. */
  const page = {
    ...opened,
    ...access,
    state,
    dispatch,
    client,
    safeRpc,
    view,
    authSession,
    actionFeedback,
    setActionFeedback,
    composerDrafts,
    sessionRevisions,
    refreshSessionDirectory,
    setSessionFilter,
    setSheet,
    leaveSettings,
  };

  const timeline = createTimeline({ ...page, loadOlderHistory: () => void bootstrap.loadOlderHistory() });
  const bootstrap = createRpcBootstrap({ ...page, timelineContainer: timeline.timelineContainer });

  const updateSession = sessionUpdater(page);
  const choice = createSessionChoice({
    ...page,
    tierReady: bootstrap.tierReady,
    providerReady: bootstrap.providerReady,
    providerUnavailable: bootstrap.providerUnavailable,
    updateSession,
    readUsageSoon: () => usage.readSoon(),
  });
  const { currentTarget } = choice;
  const newSession = createNewSession({ ...page, defaultBaselineTier: choice.defaultBaselineTier, firstSession });
  const sessionRename = createSessionRename({ ...page, updateSession });
  const sessionDeletion = createSessionDeletion({ ...page, purgeSessionCaches });
  const sessionActions = createSessionActions({ ...page, updateSession });
  const permissionReplies = createPermissionReplies(page);
  const usage = createUsagePolling(page);
  const promptCache = createPromptCache({ ...page, currentTarget, usage });
  const systemHealth = createSystemHealth(page);

  const composer = createComposerSubmit({
    ...page,
    creating: newSession.creating,
    providers: bootstrap.providers,
    catalogState: bootstrap.catalogState,
    checkWaitExpired: bootstrap.checkWaitExpired,
    providerStatus: bootstrap.providerStatus,
    currentTarget,
    firstSession,
    homeWorkspace: newSession.homeWorkspace,
    createDefaultSession: newSession.createDefaultSession,
    getDraftOwner: () => draftOwner.owner(),
  });
  const draftOwner = createDraftOwner({
    ...page,
    draftSession: composer.draftSession,
    dropDrafts: composer.resetAllDraftState,
  });

  const subagents = createSubagentSync({ ...page, agentsTabOpen });
  const readers = createContentReaders({ ...page, setChildView: subagents.setChildView });
  const revert = createRevert({
    ...page,
    fullMessageText: readers.fullMessageText,
    composerText: composer.composerText,
    setComposerText: composer.setComposerText,
  });
  const receipt = createRunReceipt(page);
  const runStop = createRunStop(page);

  const queueWithdrawalEnabled = createMemo(() => ready() && !activeArchived() && can("input.cancel", "send"));
  const cancelQueuedInput = async (sessionId: string, inputId: string): Promise<InputWithdrawal> =>
    queueWithdrawalEnabled() && sessionId === activeSessionId()
      ? withdrawInput(client, sessionId, inputId)
      : "unconfirmed";

  const currentHostname = () => (typeof window !== "undefined" ? window.location.hostname : "127.0.0.1");
  const showLogin = () => isLanEntry(currentHostname()) && !authSession() && state().connection.status !== "connected";
  const pinUnsupported = () => isUnsupported("pin.toggle");

  createPageLifecycle({
    ...page,
    auth,
    unread,
    unsaved: () => settingsDirty() || composerDrafts.unsaved() || composer.attachmentDrafts.hasDraft(),
  });
  createShortcuts({
    ...page,
    ...timeline,
    blocked: () => showLogin() || hasActiveModal() || newSession.dialogOpen(),
    openCreateModal: newSession.openDialog,
    togglePalette: () => setCmdOpen((open) => !open),
  });
  const fileDragging = createFileDrop({
    accepts: () => view() === "chat" && !!authSession() && !hasActiveModal() && !newSession.dialogOpen(),
    onFiles: composer.attachmentDrafts.add,
  });

  let lastPending = 0;
  createEffect(() => {
    const n = pendingPermissions().length;
    if (n > lastPending) setSheet((s) => (s === "controls" || s === "sessions" || s === "quota" ? null : s));
    lastPending = n;
  });

  const { openSession, selectSession } = createSessionOpener({
    ...page,
    setOpenedArchive: bootstrap.setOpenedArchive,
    closeSheet: () => setSheet(null),
    showChat: () => {
      subagents.closeChildSession();
      approvals.setApprovalInboxOpen(false);
    },
  });
  const approvals = createApprovalInbox({ ...page, openSession });

  const { tower, towerBusy, refreshTower } = createLedgerReader({
    ...page,
    ledgerOpen,
    setSubagentCountsBySession: subagents.setSubagentCountsBySession,
  });

  const runStatus = createRunStatus({
    ...page,
    recoveryPaused,
    composer,
    bootstrap,
    currentTarget,
    runningSubagents: subagents.runningSubagents,
    nowMs: usage.nowMs,
  });
  const sessionControls = createSessionControls({
    ...page,
    bootstrap,
    choice,
    composer,
    openSettings,
    currentProvider: usage.currentProvider,
  });
  const quota = createQuotaView({ ...page, currentTarget, usage, cacheState: promptCache.cacheState });

  const inspectorData = createInspectorData({
    ...page,
    inspectorOpen: inspectorOpenPref,
    inspectorTab: inspectorTabPref,
  });
  const automations = createAutomations({
    ...page,
    inspectorOpen: inspectorOpenPref,
    feedback: setActionFeedback,
    onRun: () => void refreshSessionDirectory(),
  });

  const recheckProvider = async (id: string) => {
    await client.call("provider.check", { provider_id: id });
    await bootstrap.refreshProviders();
  };

  return {
    ...navigation,
    ...opened,
    ...connecting,
    ...auth,
    ...access,
    ...choice,
    ...permissionReplies,
    ...timeline,
    ...readers,
    ...receipt,
    ...approvals,
    ...runStatus,
    ...sessionControls,
    ...quota,
    actionFeedback,
    automations,
    blockedSendMessage: composer.blockedSendMessage,
    bootstrap,
    build,
    cacheState: promptCache.cacheState,
    cancelQueuedInput,
    composer,
    composerDrafts,
    composerFocused,
    currentHostname,
    dispatch,
    fileDragging,
    inspectorData,
    newSession,
    pinUnsupported,
    queueWithdrawalEnabled,
    recheckProvider,
    refreshTower,
    revert,
    runStop,
    safeRpc,
    selectSession,
    sessionActions,
    sessionDeletion,
    sessionFilter,
    sessionRename,
    sessionRevisions,
    setActionFeedback,
    setComposerFocused,
    setSessionFilter,
    showLogin,
    state,
    subagents,
    systemHealth,
    tower,
    towerBusy,
    usage,
    warmDecision,
  };
}
