import { createSafeRpc } from "./appRpc.ts";
import { createChildSession } from "./appChildSession.ts";
import { createContentReaders } from "./appContent.ts";
import { createRevert } from "./appRevert.tsx";
import { createLedgerReader } from "./appLedger.ts";
import { createApprovalBadge } from "./appApproval.ts";
import { createInspectorData } from "./appInspectorData.ts";
import { CreateSessionDialog, DeleteSessionDialog, RenameSessionDialog } from "./AppDialogs.tsx";
import { CommandPalette } from "./CommandPalette.tsx";
import { WorkbenchInspector } from "./WorkbenchInspector.tsx";
import { forkSessionRpc, supportsRpcMethod } from "./workbenchRpc.ts";
import type { CommandPaletteItem, WorkbenchTab } from "./workbenchTypes.ts";
import { createLogMemo } from "./state.tsx";
import { visibleClock, visibleTimer } from "./visibility.ts";
import { backgroundJobsFromEvents } from "./stateCore.ts";
import { ComposerDrafts, type SubmittedDraft } from "./composerDraftCore.ts";
import { randomUuid } from "./uuid.ts";
import { getSessionTimelineProjection, selectContextUsage } from "./turnCore.ts";
import { CONTINUE_TEXT } from "./truncationCore.ts";
import { withoutModalMarker } from "./modalHistory.ts";
import { revealMessage } from "./Messages.tsx";
import type { TurnUsageSummary } from "./types.ts";
import { For, Show, batch, createEffect, createMemo, createSignal, on, onCleanup, onMount, untrack } from "solid-js";
import { setChatImagePreviewOn } from "./ChatImagePreview.tsx";
import { Settings, SettingsNav, type SettingsSection } from "./Settings.tsx";
import { PersistentCompanion } from "./PersistentCompanion.tsx";
import { AuthGeneration, SessionRevisions, type SessionChoiceOverride, acquireSendSlot, isChoiceOverrideActive, isSendSlotActive, permissionReplyFeedback, reconcilePendingSends, releaseSendSlot, requireCookie } from "./interactionCore.ts";
import { followTimeline } from "./followScroll.ts";
import { claimBuildReload, createBuildVersionCheck, watchBuildVisibility, webCommit } from "./buildVersion.ts";
import { ARCHIVED_SEND_HINT, displayTarget, restoreThinking, explainError, modelLabel, modelVisionSupport, providerAvailability, type ProviderStatus } from "./providerCore.ts";
import { SessionPanel, GlobalActions, LogoutButton } from "./Sidebar.tsx";
import { ApprovalInbox } from "./ApprovalInbox.tsx";
import { approvalInboxAvailable, type InboxSession } from "./approvalInboxCore.ts";
import { hasActiveModal } from "./modalStack.ts";
import { QuotaDetails, QuotaIndicator, TitleButton, connectionLabel } from "./TopBar.tsx";
import { canWithdrawInput, withdrawInput, type InputWithdrawal } from "./inputCancelCore.ts";
import { SubagentButtons } from "./SubagentButton.tsx";
import { formatElapsed, idleBackgroundNote, runActivity } from "./runStatusCore.ts";
import { latestChatGptFast, lastRealRequestAtMs, runCacheRemainingMs, selectExpiringQuotaWindow } from "./usageCore.ts";
import { RunReceiptDialog } from "./RunReceipt.tsx";
import { receiptAvailable } from "./runReceiptCore.ts";
import { MessageList } from "./Messages.tsx";
import { HistorySearchDialog } from "./HistorySearch.tsx";
import type { HistorySearchHit } from "./historySearchCore.ts";
import { ChildSessionOpener, SubagentLive, ToolContentReader, type SubagentLiveInfo } from "./ToolActivity.tsx";
import { SubagentDetail, SubagentList, TeamCards, type ListMemory } from "./SubagentPanel.tsx";
import { createDocked } from "./SidePanel.tsx";
import { createPanelNav, panelTab, panelTop, type PanelStack } from "./panelNav.ts";
import {AttachmentPicker,createAttachmentDrafts} from "./AttachmentPicker.tsx";
import {visionNotice} from "./attachmentsCore.ts";
import { ApprovalCards, Composer, ContextMeter, PermissionTag, QuotaExpiry, SessionControls, policyLabel } from "./Composer.tsx";
import { LedgerPanel } from "./Ledger.tsx";
import { SessionConstraintCard } from "./SessionConstraintCard.tsx";
import { FirstSession } from "./firstSessionCore.ts";
import { constraintPatch } from "./sessionConstraintCore.ts";
import { ModelThinkingPill, thinkingLabel } from "./ModelChoice.tsx";
import { applyTheme, inspectorOpenPref, inspectorTabPref, notifyPref, setInspectorOpenPref, setInspectorTabPref, setSidebarCollapsed, setThemePref, sidebarCollapsed, zhOnly, zhReason } from "./prefs.ts";
import { evaluateAwayNotification, formatDocumentTitle, nextUnreadCount } from "./awayNotifyCore.ts";
import { type SessionFilter } from "./uiCore.ts";
import { Icon, Select, Sheet } from "./ui.tsx";
import { makeDecisionWarmer, type DecisionSettings } from "./decisionCore.ts";
import type { AutoMakefunSettings, ContextUsage, CurrentProvider, DurableEvent, SubagentItem, TimelineMessage, TeamBoard, ThinkingLevel, Tier, TierBindingTarget, UltraDefaultTiers, UsageResult } from "./types.ts";
import {
  buildChildSessionView,
  mergeSubagentItems,
  splitSubagents,
  restartChildPollOnDispatch,
  hasRunningSubagent,
  SubagentRefreshGate,
  boardChanged,
  subagentPanelPoll,
} from "./subagentCore.ts";
import {
  HarnessRpcClient,
  SESSION_DIRECTORY_LIMIT,
  RpcError,
  RpcUnconfirmedError,
  isTransientDisconnectError,
  type ComposerSendParams,
  bootstrapSessionSubscription,
  refreshProviderCatalog,
  readArchivedSession,
  readOlderTimeline,
  type SessionDirectory,
  directoryReplyIsCurrent,
  fetchAuthSession,
  sendComposerDraft,
  interruptTurn,
  logoutSession,
  pairConsume,
} from "./rpc.tsx";
import {
  PHONE_PAIR_SCOPES,
  isLanEntry,
  normalizePairCode,
  watchLoginFragments,
  type DeviceRow,
  type PairInfo,
} from "./pairingCore.ts";
import { buildTierSetParams } from "./settingsCore.ts";
import {
  buildCreateSessionParams,
  createAppStore,
  needsPartBaseline,
  isMethodUnsupported,
  partitionSessions,
  workspaceOptionLabel,
  runPhaseLabel,
} from "./state.tsx";
import type {
  AuthSessionInfo,
  FeaturePreset,
  HarnessFeatures,
  PermissionDecision,
  QuotaBucketStatus,
  SessionView,
  TierBindingInfo,
} from "./types.ts";


export function SidebarFrame(props: { authSession: () => AuthSessionInfo | null; ready: () => boolean; children: import("solid-js").JSX.Element }) {
  const { authSession, ready } = props;
  return <fieldset class="auth-controls" disabled={!authSession()} data-region="sidebar" data-offline={authSession() && !ready() ? "" : undefined} title={!authSession() ? "先配对或等待重新连接" : ""}>
    {props.children}
  </fieldset>;
}

export function App() {
  createEffect(() => setChatImagePreviewOn(state().features.enable_chat_image_preview !== false));
  const { state, dispatch } = createAppStore();
  const [usageRefreshPending, setUsageRefreshPending] = createSignal(false);
  const [cacheKeepalive,setCacheKeepalive]=createSignal<import("./cacheKeepaliveCore.ts").CacheKeepaliveStatus|null>(null);
  /** usage.get 返回的当前供应商归属与上下文用量 / Current-provider attribution and context usage from usage.get. */
  const [currentProvider,setCurrentProvider]=createSignal<CurrentProvider|null>(null);
  const [usageContext,setUsageContext]=createSignal<{ usage: ContextUsage; revision?: string } | null>(null);
  const [autoMakefun, setAutoMakefun] = createSignal<AutoMakefunSettings>();
  const [ultraDefaultTiers, setUltraDefaultTiers] = createSignal<UltraDefaultTiers>();
  const [globalContextWindow,setGlobalContextWindow]=createSignal<number>(256_000);
  const [turnQuotaBySession, setTurnQuotaBySession] = createSignal<Record<string, import("./types.ts").TurnQuotaReadings>>({});
  const applyUsage = (res: Partial<UsageResult>) => {
    setCacheKeepalive(res.cache_keepalive ?? null);
    setCurrentProvider(res.current_provider ?? null);
    setUsageContext(res.context_usage ? { usage: res.context_usage, revision: res.context_usage_view_revision } : null);
    const quota = res.turn_quota;
    if (quota && Object.keys(quota.readings).length) {
      setTurnQuotaBySession(prev => ({ ...prev, [quota.session_id]: { ...prev[quota.session_id], ...quota.readings } }));
    }
  };
  const [view, setView] = createSignal<"chat" | "settings">("chat");
  const [settingsSection, setSettingsSection] = createSignal<SettingsSection>("features");
  const [settingsDirty, setSettingsDirty] = createSignal(false);
  const [cmdOpen, setCmdOpen] = createSignal(false);
  const [composerFocused, setComposerFocused] = createSignal(false);
  const [forking, setForking] = createSignal(false);
  /** 进入设置的某个分区 / Open a settings section. */
  const openSettings = (section: SettingsSection = settingsSection()) => { setSettingsSection(section); setView("settings"); setSheet(null); };
  /** 离开设置前确认未保存改动 / Confirm before leaving settings with unsaved drafts. */
  const leaveSettings = () => { if (settingsDirty() && !window.confirm("设置里有未保存的改动，离开会丢弃这些草稿。确定离开？")) return false; setSettingsDirty(false); setView("chat"); return true; };
  const [authSession, setAuthSession] = createSignal<AuthSessionInfo | null>(null);
  const [pairCode, setPairCode] = createSignal("");
  const [pairError, setPairError] = createSignal("");
  const [pairBusy, setPairBusy] = createSignal(false);
  const authGeneration=new AuthGeneration();
  const [buildMismatch,setBuildMismatch]=createSignal("");
  const [buildReloadTarget, setBuildReloadTarget] = createSignal<string>();
  const buildVersion = createBuildVersionCheck(webCommit, (warning, target) => {
    setBuildMismatch(warning);
    setBuildReloadTarget(target);
  });
  onMount(() => {
    onCleanup(watchBuildVisibility(document, () => { void buildVersion.check(); }));
    void buildVersion.check();
  });
  onCleanup(buildVersion.cancel);
  const [actionFeedback,setActionFeedback]=createSignal("");
  createEffect(() => {
    const message = actionFeedback();
    if (!message) return;
    const timer = setTimeout(() => setActionFeedback(prev => prev === message ? "" : prev), 8000);
    onCleanup(() => clearTimeout(timer));
  });
  const [timelineContainer, setTimelineContainer] = createSignal<HTMLDivElement>();
  const [timelineContent, setTimelineContent] = createSignal<HTMLDivElement>();
  let lastTimelineScrollTop = 0;
  createEffect(() => {
    const container = timelineContainer(), content = timelineContent();
    // Refs can be assigned before Solid inserts this subtree into the document.
    if (container && content) onCleanup(followTimeline(container, content));
  });

  const [subagentsBySession, setSubagentsBySession] = createSignal<Record<string, SubagentItem[]>>({});
  const [teamBoards, setTeamBoards] = createSignal<Record<string, TeamBoard | undefined>>({});
  const [subagentCountsBySession, setSubagentCountsBySession] = createSignal<Record<string, number>>({});
  const [subagentListLoading, setSubagentListLoading] = createSignal(false);
  const [subagentListErrors, setSubagentListErrors] = createSignal<Record<string, string>>({});

  const [stopInFlight, setStopInFlight] = createSignal<{ sessionId: string; runId: string }>();
  const stopping = () => !!stopInFlight() && stopInFlight()?.runId === activeSession()?.activeRunId;
  const [updatingSession,setUpdatingSession]=createSignal(false);
  // React to the connection transition, not every durable part or live delta.
  const ready = createMemo(() => !!authSession() && state().connection.status === "connected");
  const composerDrafts = new ComposerDrafts();
  const [composerComposing, setComposerComposing] = createSignal(false);
  const draftSession = createMemo(() => state().activeSessionId ?? undefined);
  const composerText = () => composerDrafts.get(draftSession());
  let draftOwner: string | undefined;
  const clearDraftOwner = () => {
    firstSession.reset();
    setUnconfirmedSends(new Map());
    setSendingSince({});
    attachmentDrafts.clearAll();
    composerDrafts.clearOwner();
    draftOwner = undefined;
  };
  createEffect(() => {
    if (!authSession() && draftOwner) untrack(clearDraftOwner);
  });
  createEffect(() => {
    const sid = draftSession();
    if (ready() && sid && composerDrafts.localEnabled() && untrack(() => composerDrafts.recoverLocal(sid))) {
      setActionFeedback("已恢复本机文字草稿，未发送。");
    }
  });
  const setComposerText = (text: string) => composerDrafts.set(draftSession(), text);
  const [autoConfig,setAutoConfig]=createSignal<DecisionSettings>();
  createEffect(()=>{if(ready())void client.call<DecisionSettings>("decision.get",{}).then(setAutoConfig).catch(()=>{});});
  const selection=()=>activeSession()?.auto_tier_selection??{tier_auto:false,effort_auto:false,baseline_tier:activeSession()?.baseline_tier??"med",baseline_effort:activeSession()?.thinking??"medium"};
  const [delivery, setDelivery] = createSignal<"queue" | "steer">("queue");
  /** 手机底部弹层 / Mobile bottom sheets. */
  const [sheet, setSheet] = createSignal<null | "sessions" | "controls" | "quota">(null);
  // 右侧面板（账本 / 子代理列表 / 子代理详情）：导航栈与浏览器历史同步 / Side panel stack mirrored into browser history.
  const [panelStack, setPanelStack] = createSignal<PanelStack>([]);
  const panelView = createMemo(() => panelTop(panelStack()));
  const openInspectorTab = (tab: WorkbenchTab) => {
    setInspectorTabPref(tab);
    setInspectorOpenPref(true);
    if (tab !== "jobs" && panelView()?.kind === "agent") panelNav.close();
  };
  const ledgerOpen = () => panelView()?.kind === "ledger" || (inspectorOpenPref() && inspectorTabPref() === "ledger");
  const subagentListOpen = () => panelView()?.kind === "agents" || (inspectorOpenPref() && inspectorTabPref() === "jobs" && panelView()?.kind !== "agent");
  const teamBoardOpen = () => view() === "chat" && (panelTab(panelView()) === "team" || (inspectorOpenPref() && inspectorTabPref() === "jobs"));
  const boardPanelOpen = () => subagentListOpen() || teamBoardOpen();
  const docked = createDocked();
  const listMemory: ListMemory = { sessionId: "", scrollTop: 0 };
  let panelOpener: HTMLElement | null = null;
  let approvalsWanted = false;
  const restoreFocusAfterPanel = () => queueMicrotask(() => {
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
      get state() { return window.history.state; },
      // 面板新条目不能继承刚关掉的弹层标记，否则弹层的延迟回退会把面板当成自己退掉 / A new panel entry must not inherit a closed modal's marker.
      pushState: (data, unused) => window.history.pushState(withoutModalMarker(data), unused),
      replaceState: (data, unused) => window.history.replaceState(data, unused),
      go: (delta) => window.history.go(delta),
    },
    token: randomUuid(),
    onChange: (stack, previous, how) => {
      if (!previous.length && stack.length && how === "push") panelOpener = document.activeElement as HTMLElement | null;
      if (!stack.length) Object.assign(listMemory, { sessionId: "", scrollTop: 0, childId: undefined, reveal: false });
      setPanelStack(stack);
      if (previous.length && !stack.length) restoreFocusAfterPanel();
    },
  });
  /** 全局快捷键：新建、搜索、收起侧栏、开关右面板 / Global shortcuts. */
  onMount(() => {
    const onShortcut = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.altKey || e.isComposing) return;
      const key = e.key.toLowerCase();
      if (e.shiftKey ? !["o", "f"].includes(key) : !["k", "b", "j", "f"].includes(key)) return;
      if (showLogin() || hasActiveModal() || createModalOpen()) return;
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
          e.preventDefault(); openHistorySearch();
        }
        return;
      }
      e.preventDefault();
      if (key === "o") { if (view() === "chat" && ready()) openCreateModal(); return; }
      if (key === "b") { setSidebarCollapsed(!sidebarCollapsed()); return; }
      if (key === "k") { setCmdOpen((v) => !v); return; }
      if (view() !== "chat") return;
      if (key === "j") { setInspectorOpenPref(!inspectorOpenPref()); return; }
    };
    window.addEventListener("keydown", onShortcut);
    onCleanup(() => window.removeEventListener("keydown", onShortcut));
  });
  /** 整个窗口都能接收拖放的文件；有弹层、在设置页或未登录时不收 / Window-wide file drop; ignored under modals, in Settings or signed out. */
  const [fileDragging, setFileDragging] = createSignal(false);
  onMount(() => {
    let depth = 0;
    const isFiles = (e: DragEvent) => !!e.dataTransfer && Array.from(e.dataTransfer.types).includes("Files");
    const accepts = () => view() === "chat" && !!authSession() && !hasActiveModal() && !createModalOpen();
    const enter = (e: DragEvent) => { if (!isFiles(e)) return; depth++; if (accepts()) setFileDragging(true); };
    const leave = (e: DragEvent) => { if (!isFiles(e)) return; depth = Math.max(0, depth - 1); if (!depth) setFileDragging(false); };
    const over = (e: DragEvent) => { if (!isFiles(e)) return; e.preventDefault(); if (e.dataTransfer) e.dataTransfer.dropEffect = accepts() ? "copy" : "none"; };
    const drop = (e: DragEvent) => {
      depth = 0; setFileDragging(false);
      if (!isFiles(e) || e.defaultPrevented) return;
      // 文件落在页面任何地方都不能让浏览器打开它 / Never let the browser navigate to a dropped file.
      e.preventDefault();
      if (accepts()) attachmentDrafts.add(Array.from(e.dataTransfer?.files ?? []));
    };
    window.addEventListener("dragenter", enter);
    window.addEventListener("dragleave", leave);
    window.addEventListener("dragover", over);
    window.addEventListener("drop", drop);
    onCleanup(() => {
      window.removeEventListener("dragenter", enter);
      window.removeEventListener("dragleave", leave);
      window.removeEventListener("dragover", over);
      window.removeEventListener("drop", drop);
    });
  });
  onMount(() => {
    const onPopState = (event: PopStateEvent) => panelNav.popstate(event.state);
    window.addEventListener("popstate", onPopState);
    onCleanup(() => { window.removeEventListener("popstate", onPopState); panelNav.dispose(); });
  });
  const [sessionFilter, setSessionFilter] = createSignal<SessionFilter>("active");

  const [renameTarget, setRenameTarget] = createSignal<{ session_id: string; title: string; lastSeq: string } | null>(null);
  const [renameText, setRenameText] = createSignal("");
  const [renaming, setRenaming] = createSignal(false);


  const [submittingPermissions, setSubmittingPermissions] = createSignal<Record<string, boolean>>({});
  const [nowMs, setNowMs] = createSignal(Date.now());
  const [sidebarNowMs, setSidebarNowMs] = createSignal(Date.now());
  const [providers,setProviders]=createSignal<ProviderStatus[]>([]);
  const [creating,setCreating]=createSignal(false);
  const [createModalOpen, setCreateModalOpen] = createSignal(false);
  const [createUltra, setCreateUltra] = createSignal(false);
  const [createTitle, setCreateTitle] = createSignal("");
  const [createWsMode, setCreateWsMode] = createSignal<"existing" | "custom">("existing");
  const [createWsSelected, setCreateWsSelected] = createSignal("default");
  const [createWsCustom, setCreateWsCustom] = createSignal("");
  const [createError, setCreateError] = createSignal("");
  const [archivingId, setArchivingId] = createSignal<string | null>(null);
  const [deleteTarget, setDeleteTarget] = createSignal<{ session_id: string; title: string; lastSeq: string } | null>(null);
  const [deletingSession, setDeletingSession] = createSignal(false);
  const [sendingSessions, setSendingSessions] = createSignal<Record<string, number>>({});
  const isSessionSending = (sid = draftSession()) => isSendSlotActive(sendingSessions(), sid);
  const sending = () => isSessionSending("") || isSessionSending();
  const firstSession = new FirstSession();
  const keepHome = () => !draftSession() && (!!composerDrafts.get(undefined) || isSessionSending(""));
  const [sendingSince,setSendingSince]=createSignal<Record<string,number>>({});
  const sessionRevisions=new SessionRevisions();
  const [sessionChoices,setSessionChoices]=createSignal<Record<string,SessionChoiceOverride>>({});
  const [catalogState, setCatalogState] = createSignal<"pending" | "loaded" | "unknown">("pending");
  const providerStatus = (id: string) => providers().find(p => p.provider_id === id);
  const providerReady = (id: string) => providerAvailability(providerStatus(id)) === "ready";
  const providerUnavailable = (id: string) => {
    const provider = providerStatus(id);
    return provider ? providerAvailability(provider) === "unavailable" : catalogState() === "loaded";
  };
  const tierReady = (tier: Tier) => {
    const t = state().tiers.find(t => t.tier === tier);
    return !!t && (providerReady(t.primary.provider_id) ||
      providerUnavailable(t.primary.provider_id) && !!t.fallback && providerReady(t.fallback.provider_id));
  };
  const catalogTargets: Parameters<typeof refreshProviderCatalog>[1] = {
    onProviders: setProviders,
    onTiers: (tiers, availableModels) => dispatch({ type: "tiers.updated", tiers, availableModels }),
    onCatalogSettled: loaded => setCatalogState(previous => loaded ? "loaded" : previous === "pending" ? "unknown" : previous),
  };
  const refreshProviders = () => refreshProviderCatalog(client, catalogTargets);
  // A hot-switched server answers before its provider check finishes; reload until every entry is checked.
  // Bounded, so a server that never checks (an older backend under a newer page) is not polled forever.
  const providersUnchecked = createMemo(() => providers().some(p => providerAvailability(p) === "checking"));
  const [checkWaitExpired, setCheckWaitExpired] = createSignal(false);
  createEffect(() => {
    setCheckWaitExpired(false);
    if (!ready() || !providersUnchecked()) return;
    // Older servers can stay unchecked, or a recheck reply can be lost. Once the
    // local wait budget is spent, let the server validate an explicit send.
    const timer = setTimeout(() => setCheckWaitExpired(true), 30_000);
    onCleanup(() => clearTimeout(timer));
  });
  let providerRechecks = 0;
  createEffect(() => {
    if (!ready() || !providers().some(p => providerAvailability(p) === "checking")) { providerRechecks = 0; return; }
    if (providerRechecks++ >= 20) return;
    onCleanup(visibleTimer(() => void safeRpc(refreshProviders), 1500, true));
  });

  const wsUrl = () => {
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${window.location.host}/rpc`;
  };

  const [timelineEnabled, setTimelineEnabled] = createSignal(false);
  const [openedArchive, setOpenedArchive] = createSignal<string | null>(null);
  let directoryGseq: string | undefined;
  let directoryWanted = 0n;
  let unreadCount = 0;
  const baseTitle =
    typeof document !== "undefined"
      ? document.title.replace(/^\(\d+\)\s+/, "").trim() || "Minar"
      : "Minar";
  const setUnreadCount = (next: number) => {
    unreadCount = next;
    if (typeof document !== "undefined") {
      document.title = formatDocumentTitle(baseTitle, unreadCount);
    }
  };
  let directoryTimer: (() => void) | undefined;
  onCleanup(() => directoryTimer?.());
  let directoryInFlight = false;

  // A scheduled launch can be skipped after features.set has already returned.
  createEffect(() => {
    if (!ready() || view() !== "settings" || settingsSection() !== "advanced") return;
    let disposed = false;
    const refresh = async () => {
      const previous = untrack(autoMakefun);
      try {
        const result = await client.call<{ auto_makefun?: AutoMakefunSettings }>("features.get", { scope: "machine" });
        if (!disposed && previous === autoMakefun()) setAutoMakefun(result.auto_makefun);
      } catch { /* Keep the last successful settings snapshot while disconnected. */ }
    };
    void refresh();
    const stop = visibleTimer(() => void refresh(), 15_000);
    onCleanup(() => { disposed = true; stop(); });
  });
  const [recoveryPaused, setRecoveryPaused] = createSignal(false);
  const purgeSessionCaches = (sid: string) => {
    setSubagentsBySession((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setTeamBoards((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setSubagentCountsBySession((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setSubagentListErrors((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setTurnQuotaBySession((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setSessionChoices((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setSendingSince((prev) => { if (!(sid in prev)) return prev; const next = { ...prev }; delete next[sid]; return next; });
    setUnconfirmedSends((prev) => { if (!prev.has(sid)) return prev; const next = new Map(prev); next.delete(sid); return next; });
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
        setTimelineEnabled(false);
        setCatalogState("pending");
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
      try { storage = globalThis.localStorage; } catch { /* Disabled by the browser. */ }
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
          reconcileUnconfirmedSends(note.baseline.timeline);
          dispatch({ ...note, keepHome: keepHome() });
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
                try { window.focus(); } catch { /* ignore */ }
                dispatch({ type: "session.select", sessionId: awayDecision.sessionId });
                setSheet(null);
                notification.close();
              };
            } catch { /* 忽略通知创建异常 / Ignore notification constructor error. */ }
          }
          if (note.event.type === "session.deleted" && typeof note.event.data.session_id === "string") {
            composerDrafts.forget(note.event.data.session_id);
            purgeSessionCaches(note.event.data.session_id);
          }
          reconcileUnconfirmedSends([note.event]);
          if(note.event.type==="run.started" && note.event.stream_id===state().activeSessionId)setActionFeedback("");
          if(note.event.type==="run.finished" && note.event.stream_id===state().activeSessionId)setActionFeedback(prev=>/正在停止|正在收尾|等待同步|finalizing/.test(prev)?(note.event.data.status === "cancelled" ? "已停止" : "回合已结束"):prev);
          dispatch({ type: "event.received", event: note.event, keepHome: keepHome() });
          if (boardChanged(note.event.type) && note.event.stream_id === state().activeSessionId && boardPanelOpen()) {
            void refreshSubagents(note.event.stream_id, true);
          }
          if (note.event.type === "subagent.started" || note.event.type === "subagent.completed" || note.event.type === "subagent.failed") {
            const sid = note.event.stream_id;
            if (sid && sid === state().activeSessionId) {
              restartChildPollOnDispatch(note.event, childView(), restartChildPoll);
            }
          }
          if(note.event.type==="provider.warning" || note.event.type==="run.finished")void safeRpc(refreshProviders);
          if(note.event.type==="run.finished" || note.event.type==="context.activated")setUsageRefreshPending(true);
          break;
        }
        case "stream.snapshot":
          dispatch({ type: "stream.snapshot", block: note.block });
          break;
        case "stream.delta":
          dispatch({ type: "stream.delta", delta: note.delta });
          break;
        case "watermark":
        case "resume.synced":
          scheduleDirectoryRefresh(note.gseq);
          break;
        case "server.warning":
          if (note.warning?.code === "SESSION_REVOKED") {
            setAuthSession(null);
            dispatch({
              type: "notice.push",
              message:
                "设备已被撤销或已过期，请重新配对",
            });
            break;
          }
          dispatch({
            type: "notice.push",
            message: `Server warning: ${JSON.stringify(note.warning)}`,
          });
          break;
      }
    },
    onCapabilityUnsupported: (method) => {
      dispatch({ type: "capability.unsupported", method });
    },
  });

  // 输入框聚焦时预热决策后端连接池（前端 30s 节流）/ Warm the decision pool on composer focus (30s client throttle).
  const warmDecision = makeDecisionWarmer(() => client.call("decision.warm", {}));

  function applyDirectory(directory: SessionDirectory) {
    const items = Array.isArray(directory?.items) ? directory.items : [];
    // 晚到的旧快照只合并会话条目（逐项判新旧），不覆盖工作区列表 / A late, older snapshot merges items only; it never replaces workspaces.
    const current = directoryReplyIsCurrent(directory?.directory_gseq, directoryGseq);
    dispatch({ type: "session.directory_synced", items, workspaces: current ? directory?.workspaces : undefined, openedArchive: openedArchive(), keepHome: keepHome() });
    if (directory?.directory_gseq !== undefined && current) {
      directoryGseq = directory.directory_gseq;
    }
  }

  // Watermarks cover all durable activity, even outside the selected timeline.
  // Coalesce them into a bounded-rate delta query, not one request per event.
  function scheduleDirectoryRefresh(gseq: string) {
    if (BigInt(gseq) > directoryWanted) directoryWanted = BigInt(gseq);
    if (!client.isConnected || directoryGseq === undefined || directoryWanted <= BigInt(directoryGseq)
      || directoryTimer !== undefined || directoryInFlight) return;
    directoryTimer = visibleTimer(() => {
      directoryTimer = undefined;
      const connection = client.initResult;
      directoryInFlight = true;
      void refreshSessionDirectory(true).then((ok) => {
        directoryInFlight = false;
        if (ok || connection !== client.initResult) scheduleDirectoryRefresh("0");
      });
    }, 1200, true);
  }

  async function refreshSessionDirectory(incremental = false): Promise<boolean> {
    const connection = client.initResult;
    const res = await safeRpc(() => client.call<SessionDirectory>("session.list",
      incremental && directoryGseq !== undefined ? { after_gseq: directoryGseq, limit: SESSION_DIRECTORY_LIMIT } : { limit: SESSION_DIRECTORY_LIMIT }));
    if (!res.ok || connection !== client.initResult) return false;
    applyDirectory(res.value);
    return true;
  }

  const timelineTarget = createMemo(() => {
    const id = state().activeSessionId;
    if (!id || !state().sessions[id]) return null;
    return state().sessions[id].archived ? null : id;
  });
  createEffect(() => {
    if (!timelineEnabled()) return;
    const target = timelineTarget();
    setTimelineFailed(false);
    const connection = client.initResult;
    void safeRpc(() => client.setTimelineSession(target)).then(result => {
      if (connection !== client.initResult || target !== timelineTarget()) return;
      setLoadedTimeline(target);
      if (!result.ok) setTimelineFailed(true);
    });
  });
  // 订阅补齐前显示加载中，成败都结束，不会卡住 / Show loading until the replay barrier settles, either way.
  const [timelineFailed, setTimelineFailed] = createSignal(false);
  const [loadedTimeline, setLoadedTimeline] = createSignal<string | null>(null);
  const historyLoading = () => {
    const id = state().activeSessionId;
    return !!id && loadedTimeline() !== id && (timelineTarget() === id || archiveTarget() === id);
  };

  const [olderLoading, setOlderLoading] = createSignal(false);
  async function loadOlderHistory() {
    const session = activeSession();
    const connection = client.initResult;
    const before = session?.historyBeforeSeq;
    const container = timelineContainer();
    if (!connection || !session || !before || !container || olderLoading() || historyLoading()) return;
    const id = session.session_id;
    const stillOpen = () => connection === client.initResult && timelineTarget() === id &&
      state().sessions[id]?.historyBeforeSeq === before && container === timelineContainer();
    setOlderLoading(true);
    try {
      const result = await safeRpc(() => readOlderTimeline(client, id, before, stillOpen));
      if (!result.ok || !result.value || !stillOpen()) return;
      const { scrollHeight, scrollTop } = container;
      dispatch({ type: "session.history_prepended", sessionId: id, before, ...result.value });
      container.scrollTop = scrollTop + (container.scrollHeight - scrollHeight);
    } finally {
      setOlderLoading(false);
    }
  }

  const archiveTarget = createMemo(() => {
    const id = openedArchive();
    return id && state().activeSessionId === id && state().sessions[id]?.archived ? id : null;
  });
  createEffect(() => {
    const id = archiveTarget();
    if (!id || !timelineEnabled()) return;
    let cancelled = false;
    const connection = client.initResult;
    onCleanup(() => { cancelled = true; });
    void safeRpc(() => readArchivedSession(client, id, () => !cancelled && connection === client.initResult,
      (events) => dispatch({ type: "session.history_loaded", sessionId: id, events }))).then(() => { if (!cancelled) setLoadedTimeline(id); });
  });

  const safeRpc = createSafeRpc(dispatch);

  let bootstrapped = false;
  async function connectAndBootstrap() {
    try {
      const connection = await client.connect();
      const firstBootstrap = !bootstrapped;
      const boot = bootstrapSessionSubscription(client, {
        ...catalogTargets,
        applyDirectory,
        activeSession: () => state().activeSessionId,
        onError: (err) => dispatch({ type: "notice.push", message: err instanceof Error ? err.message : String(err) }),
      });
      const features = firstBootstrap ? safeRpc(async () => {
        const featRes = await client.call<{
          features: HarnessFeatures;
          active_preset?: FeaturePreset;
          auto_makefun?: AutoMakefunSettings;
          ultra_default_tiers?: UltraDefaultTiers;
          global_context_window?: number;
        }>("features.get", { scope: "machine" });
        if (connection !== client.initResult) return;
        setAutoMakefun(featRes.auto_makefun);
        setUltraDefaultTiers(featRes.ultra_default_tiers);
        if (typeof featRes?.global_context_window === "number") {
          setGlobalContextWindow(featRes.global_context_window);
        }
        if (featRes?.features) {
          dispatch({
            type: "features.updated",
            features: featRes.features,
            activePreset: featRes.active_preset ?? null,
          });
        }
      }) : undefined;
      await boot;
      if (connection !== client.initResult) return;
      setTimelineFailed(false);
      setTimelineEnabled(true);
      if (!firstBootstrap) return;
      await features;
      if (connection !== client.initResult) return;
      bootstrapped = true;
      await safeRpc(async () => {
        const usageSession = state().activeSessionId;
        const usageRes = await client.call<{
          quota_buckets?: QuotaBucketStatus[];
          cache_ttl_remaining_ms?: number | null;
          cache_keepalive?: import("./cacheKeepaliveCore.ts").CacheKeepaliveStatus;
          refreshing?: boolean;
          turn_quota?: UsageResult["turn_quota"];
        }>("usage.get", {session_id:usageSession??undefined});
        if (connection !== client.initResult || usageSession !== state().activeSessionId) return;
        if (usageRes?.refreshing || usageRes?.turn_quota?.pending) setUsageRefreshPending(true);
        if (usageRes) {
          applyUsage(usageRes as Partial<UsageResult>);
          dispatch({
            type: "usage.updated",
            quotaBuckets: usageRes.quota_buckets,
            cacheTtlRemainingMs: usageRes.cache_ttl_remaining_ms ?? null,
            observedAtMs: Date.now(),
          });
        }
      });
    } catch (err) {
      if (client.isConnected) setTimelineFailed(true);
      dispatch({
        type: "notice.push",
        message: `连接失败：${err instanceof Error ? err.message : String(err)}`,
      });
    }
  }

  onMount(async () => {
    let usageBusy = false;
    let lastUsagePoll=0;
    onCleanup(visibleClock(() => setNowMs(Date.now()), 1000));
    onCleanup(visibleClock(() => setSidebarNowMs(Date.now()), 30_000));
    const timer = visibleTimer(() => {
      if (client.isConnected && (usageRefreshPending() || Date.now()-lastUsagePoll>15000) && !usageBusy) {
        usageBusy = true;lastUsagePoll=Date.now();
        // RPC 只读快照；后台刷新中才轮询，不制造并行探针 / Poll snapshots only while refreshing; never spawn parallel probes.
        const usageSession = state().activeSessionId;
        const usageConnection = client.initResult;
        void client.call<{ quota_buckets?: QuotaBucketStatus[]; cache_ttl_remaining_ms?:number|null; cache_keepalive?:import("./cacheKeepaliveCore.ts").CacheKeepaliveStatus; refreshing?: boolean; turn_quota?: UsageResult["turn_quota"] }>("usage.get", {session_id:usageSession??undefined})
          .then((res) => {
            if (usageConnection !== client.initResult || usageSession !== state().activeSessionId) return;
            applyUsage(res as Partial<UsageResult>);
            dispatch({ type: "usage.updated", quotaBuckets: res.quota_buckets, cacheTtlRemainingMs:res.cache_ttl_remaining_ms??null, observedAtMs: Date.now() });
            setUsageRefreshPending(!!(res.refreshing || res.turn_quota?.pending));
          }).catch(() => setUsageRefreshPending(false)).finally(() => { usageBusy = false; });
      }
    }, 1000);
    onCleanup(() => {
      timer();
      client.disconnect();
    });

    const restoreCookie = async (): Promise<boolean> => {
      const version=authGeneration.current();
      let session = await fetchAuthSession();
      if (!session && !isLanEntry(window.location.hostname)) {
        const response = await fetch("/auth/local/browser", {method:"POST", credentials:"same-origin"});
        if (!response.ok) throw new Error("本机登录失败");
        session = await fetchAuthSession();
      }
      if(!authGeneration.isCurrent(version))return !!authSession();
      setAuthSession(session);
      if (session && !client.isConnected) await connectAndBootstrap();
      return !!session;
    };
    const fragments = watchLoginFragments(window, pairWith, async () => {
      setPairError("链接已失效：配对链接已过期或已被使用");
      return restoreCookie();
    });
    const refreshAuth = async () => {
      try {
        const hadSession = !!authSession();const version=authGeneration.current();
        let session = await fetchAuthSession();
      if (!session && !isLanEntry(window.location.hostname)) {
        const response = await fetch("/auth/local/browser", {method:"POST", credentials:"same-origin"});
        if (!response.ok) throw new Error("本机登录失败");
        session = await fetchAuthSession();
      }
        if(!authGeneration.isCurrent(version))return;
        setAuthSession(session);
        if (!session) client.disconnect();
        else if (!hadSession) await connectAndBootstrap();
      } catch { /* 离线保留重连机会 / Keep reconnect possible while offline. */ }
    };
    const authTimer = visibleTimer(() => void refreshAuth(), 12 * 60 * 60 * 1000);
    const visible = () => {
      if (document.visibilityState === "visible" || !document.hidden) {
        setUnreadCount(nextUnreadCount(unreadCount, { hidden: false, decision: null }));
      }
    };
    document.addEventListener("visibilitychange", visible);
    onCleanup(() => {
      fragments.dispose(); authTimer();
      document.removeEventListener("visibilitychange", visible);
      setUnreadCount(0);
    });
    if (await fragments.initial) return;
    try {
      await restoreCookie();
    } catch { /* 尚未认证或离线 / Not authenticated yet or offline. */ }
  });

  const activeSession = createMemo(() => {
    const sid = state().activeSessionId;
    return sid ? state().sessions[sid] ?? null : null;
  });
  const activeSessionId = createMemo(() => activeSession()?.session_id ?? null);
  const activeEvents = createLogMemo(() => activeSession()?.events ?? []);
  const activeRunId = createMemo(() => activeSession()?.activeRunId ?? null);
  const [shownReceipt, setShownReceipt] = createSignal<{ sessionId: string; runId: string }>();
  const canReadReceipt = createMemo(() => {
    const { advertisedMethods, unsupportedMethods } = state().connection;
    return ready() && receiptAvailable(advertisedMethods, unsupportedMethods);
  });
  createEffect(() => {
    const shown = shownReceipt();
    if (shown && (!canReadReceipt() || shown.sessionId !== activeSessionId() || view() !== "chat")) setShownReceipt(undefined);
  });
  const openReceipt = (sessionId: string, runId: string) => {
    if (canReadReceipt() && sessionId === activeSessionId()) setShownReceipt({ sessionId, runId });
  };
  const activeArchived = createMemo(() => Boolean(activeSession()?.archived));
  const queueWithdrawalEnabled = createMemo(() => {
    const { advertisedMethods, unsupportedMethods, device } = state().connection;
    return ready() && !activeArchived() && canWithdrawInput(advertisedMethods, unsupportedMethods,
      device?.scopes ?? authSession()?.scopes ?? []);
  });
  const cancelQueuedInput = async (sessionId: string, inputId: string): Promise<InputWithdrawal> =>
    queueWithdrawalEnabled() && sessionId === activeSessionId()
      ? withdrawInput(client, sessionId, inputId) : "unconfirmed";

  const partitionedSessions = createMemo(() => partitionSessions(state().sessions));
  const backgroundJobs = createMemo(() => backgroundJobsFromEvents(activeEvents()));
  const backgroundJobState = (status: string) => ({ running: "正在运行", succeeded: "已完成", failed: "失败", timed_out: "超时", cancelled: "已取消", interrupted: "重启中断" } as Record<string, string>)[status] ?? status;
  const activeSessions = createMemo(() => partitionedSessions().active);
  const archivedSessions = createMemo(() => partitionedSessions().archived);

  /** 只有管理权限的设备才看得到配对页 / Only devices with manage may open the pairing page. */
  const canManage = createMemo(() => {
    const scopes = state().connection.device?.scopes ?? authSession()?.scopes ?? [];
    return scopes.includes("manage");
  });

  const liveBlockList = createMemo(() => {
    const s = activeSession();
    return s ? Object.values(s.liveBlocks) : [];
  });

  let usageSessionId:string|null|undefined;
  createEffect(()=>{const id=state().activeSessionId;if(id!==usageSessionId){usageSessionId=id;setCacheKeepalive(null);setCurrentProvider(null);setUsageContext(null);setUsageRefreshPending(true);dispatch({type:"usage.updated",cacheTtlRemainingMs:null,observedAtMs:Date.now()});}});
  const remainingCacheMs = createMemo(() => {
    const base = state().cacheTtlRemainingMs;
    const obs = state().cacheTtlObservedAtMs;
    if (base === null || obs === null) return null;
    return Math.max(0, base - (nowMs() - obs));
  });

  const quotaOrder = ["agy:gemini", "claude:weekly", "gpt:subscription"];

  /** 消费一次性凭据；片段入口已在调用前清除秘密。/ Consume one-shot credentials; fragment ingress clears secrets before calling. */
  const pairWith = async (raw: string, local = false): Promise<boolean> => {
    if(pairBusy())return false;
    const version=authGeneration.begin();
    setPairBusy(true);setActionFeedback("正在配对并连接…");
    setPairError("");
    const normalized = normalizePairCode(raw);
    const codeOrKey = normalized ?? raw.trim();
    if (!codeOrKey) {setPairError("请输入配对码");setPairBusy(false);return false;}
    try {
      const label = isLanEntry(window.location.hostname) ? "phone" : "web-client";
      await pairConsume(codeOrKey, label, "", local);
      bootstrapped = false;
      client.disconnect();
      if (local) openSettings("devices");
      setPairCode("");
      if (window.location.hash.startsWith("#p=")) {
        window.history.replaceState(null, "", window.location.pathname);
      }
      const session = requireCookie(await fetchAuthSession());
      if(!authGeneration.isCurrent(version))return false;
      authGeneration.begin(); // 登录提交也推进代际，淘汰配对期间的旧探测 / Committing login invalidates probes started during pairing.
      setAuthSession(session);
      await connectAndBootstrap();
      if(!client.isConnected)throw new Error("已配对，但连接未就绪，请检查连接提示后重试");
      setActionFeedback("配对成功，已连接");
      return true;
    } catch (err) {
      setPairError(err instanceof Error ? err.message : String(err));
      setActionFeedback("配对失败，请查看原因后重试");
      return false;
    } finally { setPairBusy(false); }
  };

  const handlePair = async (e: Event) => {
    e.preventDefault();
    await pairWith(pairCode());
  };

  const createPair = async (): Promise<PairInfo> =>
    client.mutate<PairInfo>("device.pair.create", {
      label: isLanEntry(window.location.hostname) ? "phone" : "desktop",
      scopes: [...PHONE_PAIR_SCOPES],
      ttl_seconds: 120,
    });

  const listDevices = async (): Promise<DeviceRow[]> => {
    const res = await client.call<{ items?: DeviceRow[] }>("device.list", {});
    return Array.isArray(res?.items) ? res.items : [];
  };

  const revokeDevice = async (deviceId: string): Promise<void> => {
    await client.mutate("device.revoke", { device_id: deviceId });
  };

  const handleLogout = async () => {
    const s = authSession();
    if (!s) return;
    await logoutSession(s.csrf_token);
    bootstrapped = false;
    client.disconnect();
    setAuthSession(null);
  };
  const logoutFromSettings = async () => {
    if (settingsDirty() && !window.confirm("设置里有未保存的改动，注销会丢弃这些草稿。确定注销？")) return;
    await handleLogout();
    setSettingsDirty(false);
  };

  const attachmentDrafts=createAttachmentDrafts(()=>activeSession()?.session_id,()=>authSession()?.csrf_token??"",setActionFeedback);
  const restoreWithdrawnDraft = (message: TimelineMessage) => {
    const sid = message.session_id;
    if (sid !== activeSessionId() || view() !== "chat" || activeArchived() || message.contentDeferred || message.attachments?.length) {
      setActionFeedback("当前无法恢复这条消息，请切回原会话并检查正文或附件。");
      return;
    }
    if (currentUnconfirmedSend() || composerComposing() || isSessionSending(sid) || attachmentDrafts.items().length || !composerDrafts.restoreEmpty(sid, message.text)) {
      setActionFeedback("当前有草稿或发送操作，未覆盖。可以复制原文。");
      return;
    }
    setActionFeedback("已恢复到草稿，未发送");
  };
  const imageNotice=()=>{const t=currentTarget();const prov=providers().find(p=>p.provider_id===t.provider_id);return visionNotice(prov?.kind??"",t.model_id,modelVisionSupport(prov,t.model_id,state().availableModels));};
  const ROUTE_CHECKING_HINT = "正在检查当前模型的登录状态，草稿会保留";
  const blockedSendMessage = (reason: "sending" | "disconnected" | "unsupported" | "route"): string => {
    if (reason === "route") return ROUTE_CHECKING_HINT;
    if (reason === "sending") return "上一条消息仍在发送中，请等待服务端确认后再发";
    if (reason === "disconnected") {
      return state().connection.status === "connecting"
        ? "正在连接服务，当前消息未发出，请连接恢复后重试"
        : "连接已断开，当前消息未发出，请等待重连后重试";
    }
    return "当前服务不支持发送消息，未发出";
  };

  type PendingSend = { draft: SubmittedDraft; params: ComposerSendParams; commandId: string; deviceId: string };
  const [unconfirmedSends, setUnconfirmedSends] = createSignal(new Map<string, PendingSend>());
  const currentUnconfirmedSend = createMemo(() => {
    const pending = unconfirmedSends().get(draftSession() ?? "");
    return pending?.deviceId === state().connection.device?.id ? pending : undefined;
  });
  const routeChecking = createMemo(() => ready() && !activeSession()?.archived && !currentUnconfirmedSend()
    && (catalogState() === "pending" || (catalogState() === "loaded" && !checkWaitExpired()
      && providerAvailability(providerStatus(currentTarget().provider_id)) === "checking")));
  createEffect(() => {
    if (!routeChecking()) setActionFeedback(prev => prev === ROUTE_CHECKING_HINT ? "" : prev);
  });
  const unconfirmedHint = "送达未确认；连接恢复后可重试确认上一条，当前草稿会保留";
  const reconcileUnconfirmedSends = (events: readonly DurableEvent[]) => {
    const current = unconfirmedSends();
    if (current.size === 0 || events.length === 0) return;
    const { remaining, confirmed } = reconcilePendingSends(current, events);
    if (confirmed.length === 0) return;
    setUnconfirmedSends(remaining);
    for (const { sessionId, entry } of confirmed) {
      composerDrafts.confirm(entry.draft, attachmentDrafts.remove);
      if ((draftSession() ?? "") === sessionId && actionFeedback() === unconfirmedHint) {
        setActionFeedback("");
      }
    }
  };

  const handleSendTurn = async (e: Event) => {
    e.preventDefault();
    if (sending()) {
      setActionFeedback(blockedSendMessage("sending"));
      return;
    }
    if (!ready()) {
      setActionFeedback(blockedSendMessage("disconnected"));
      return;
    }
    if (isUnsupported("turn.send")) {
      setActionFeedback(blockedSendMessage("unsupported"));
      return;
    }
    const s = activeSession();
    const retry = currentUnconfirmedSend();
    const attachments = attachmentDrafts.items();
    if (!retry) {
      if (routeChecking()) {
        setActionFeedback(ROUTE_CHECKING_HINT);
        return;
      }
      if (s?.archived) {
        setActionFeedback(ARCHIVED_SEND_HINT);
        return;
      }
      if (!composerText().trim() && !attachments.length) {
        setActionFeedback("请输入消息或添加附件后再发送");
        return;
      }
      if (!attachmentDrafts.ready()) { setActionFeedback("请等待上传完成，或重试失败的附件"); return; }
      if (attachments.some(a => a.file.type.startsWith("image/")) && imageNotice() && !imageNotice()?.startsWith("图片未送达")) {
        setActionFeedback(imageNotice()!); return;
      }
    }
    const connection = client.initResult;
    if (!connection?.device.id || connection.device.id !== authSession()?.device_id) {
      setActionFeedback("登录状态已变化，消息未发出。请重新连接。");
      return;
    }
    if (!s && creating()) {
      setActionFeedback("正在创建会话，请等待完成后再发送。");
      return;
    }
    const sendOwner = draftOwner;
    // Capture at submission, not once the newly created session happens to be visible.
    let draft = retry?.draft ?? composerDrafts.capture(s?.session_id, attachments.map(a => a.key));
    let attachmentIds = attachments.flatMap(a => a.uploaded ? [a.uploaded.id] : []);
    const submittedDelivery = delivery();
    let sendSessionKey = s?.session_id ?? "";
    setSendingSessions((v) => acquireSendSlot(v, sendSessionKey));
    const SLOW_SEND_HINT = "正在等待服务端确认发送（若正在同步历史会稍候），请勿重复提交…";
    const slowTimer = setTimeout(() => {
      if (isSessionSending(sendSessionKey) && (draftSession() ?? "") === sendSessionKey) {
        setActionFeedback(SLOW_SEND_HINT);
      }
    }, 3000);
    try {
      if (!s) {
        const workspace = homeWorkspace();
        const created = await createDefaultSession(connection.device.id);
        if (!created) return;
        if (sendOwner !== draftOwner || connection.device.id !== authSession()?.device_id) {
          setActionFeedback("登录设备已变化，未继续发送。");
          return;
        }
        const sid = created.sessionId;
        // Bind an acknowledged session even across a disconnect. Never redirect
        // the draft to a newly selected conversation or send on a stale route.
        const switched = !!draftSession() && draftSession() !== sid;
        const canContinue = !switched && workspace === homeWorkspace() && view() === "chat";
        sessionRevisions.acknowledge(sid, created.seq);
        batch(() => {
          if (composerDrafts.moveUnassigned(sid)) draft = { ...draft, session: sid };
          setSendingSessions(v => acquireSendSlot(releaseSendSlot(v, sendSessionKey), sid));
          sendSessionKey = sid;
          if (switched) return;
          setSessionFilter("active");
          dispatch({ type: "session.select", sessionId: sid, title: created.title });
          if (canContinue) setSheet(null);
        });
        if (!canContinue || connection !== client.initResult || !ready()) {
          // 暂存附件跟着草稿去新会话并开始上传 / Staged files follow the draft to the new session.
          void attachmentDrafts.adopt(sid).catch(() => {});
          setActionFeedback(`已创建「${created.title}」，消息未发出，请回到该会话核对草稿后发送。`);
          if (ready()) void refreshSessionDirectory();
          return;
        }
        // Creation supplied the id and revision already; a slow directory read must not delay the send.
        void refreshSessionDirectory();
        if (attachments.some(a => a.status === "staged")) {
          try { attachmentIds = [...attachmentIds, ...await attachmentDrafts.adopt(sid)]; }
          catch {
            setActionFeedback(`已创建「${created.title}」，但附件上传失败，消息未发出；在附件上点“重试”后再发送。`);
            return;
          }
        }
      }
      const sid = sendSessionKey;
      const expectedSeq = s?.lastSeq ?? sessionRevisions.next(sid, state().sessions[sid]?.lastSeq ?? "0");
      // Retry the same request body: expected_seq is part of the server's dedupe hash.
      const attempt: PendingSend = retry ?? {
        draft, deviceId: connection.device.id, commandId: randomUuid(),
        params: { session_id: sid, expected_seq: expectedSeq, text: draft.text,
          attachments: attachmentIds, delivery: submittedDelivery },
      };
      const remember = (pending: boolean) => setUnconfirmedSends(old => {
        const next = new Map(old);
        if (pending) next.set(sid, attempt);
        else next.delete(sid);
        return next;
      });
      setActionFeedback("");
      setSendingSince(v => ({ ...v, [sid]: Date.now() }));
      composerDrafts.submitting(draft);
      try {
        await sendComposerDraft(client, attempt.params, () => {
          if (sendOwner === draftOwner) composerDrafts.confirm(draft, attachmentDrafts.remove);
        }, attempt.commandId, {
          onWaiting: () => { if (sendOwner === draftOwner) setActionFeedback("部署切换中，稍后自动发送"); },
        });
        if (sendOwner !== draftOwner) return;
        remember(false);
        setActionFeedback(prev => prev === SLOW_SEND_HINT || prev === blockedSendMessage("sending") ? "" : prev);
      } catch (err) {
        if (sendOwner !== draftOwner) return;
        setSendingSince(v => { const n = { ...v }; delete n[sid]; return n; });
        if (err instanceof RpcUnconfirmedError || isTransientDisconnectError(err) || (retry && !(err instanceof RpcError))) {
          remember(true);
          // The durable enqueue can arrive before the response packet is lost.
          // Resolve that race now instead of offering an unnecessary retry.
          reconcileUnconfirmedSends(state().sessions[sid]?.events ?? []);
          if (unconfirmedSends().has(sid)) setActionFeedback(unconfirmedHint);
        } else {
          remember(false);
          composerDrafts.notSent(draft);
          if (!(err instanceof RpcError && err.isCapabilityUnsupported)) {
            dispatch({ type: "notice.push", message: err instanceof RpcError ? `${err.method}: ${err.message}` : String(err) });
          }
          setActionFeedback(retry ? "无法确认上一条消息，请查看错误提示" : "发送失败，请查看错误提示后重试");
        }
      }
    } finally {
      clearTimeout(slowTimer);
      setSendingSessions((v) => releaseSendSlot(v, sendSessionKey));
    }
  };

  const handleStopRun = async () => {
    const s = activeSession(), auth = authSession();
    if (!s?.activeRunId || !auth || stopping()) return;
    const stop = { sessionId: s.session_id, runId: s.activeRunId };
    setStopInFlight(stop);
    setActionFeedback("正在停止…");
    try {
      const res = await safeRpc(() => interruptTurn(stop.sessionId, stop.runId, auth.csrf_token));
      if (stopInFlight() !== stop || activeSession()?.session_id !== stop.sessionId) return;
      if (activeSession()?.activeRunId !== stop.runId) {
        setActionFeedback(prev => prev === "正在停止…" ? "回合已结束" : prev);
      } else if (!res.ok) {
        setActionFeedback("未能确认停止，请重试");
      } else if (res.value.status === "already_terminal") {
        setActionFeedback("回合已结束，等待同步");
        if (client.isConnected) void refreshSessionDirectory();
      } else {
        setActionFeedback("已发送停止请求，正在收尾");
      }
    } finally {
      if (stopInFlight() === stop) setStopInFlight(undefined);
    }
  };

  const handlePermissionReply = async (permissionId: string, decision: PermissionDecision) => {
    let expired = false;
    setSubmittingPermissions((prev) => ({ ...prev, [permissionId]: true }));
    try {
      const reply=await safeRpc(() =>
        client.mutate(
          "permission.reply",
          {
            permission_id: permissionId,
            decision,
          },
          { dedupeKey: `permission.reply:${permissionId}` },
        ).catch(err => {
          if (err instanceof RpcError && err.codeName === "NOT_FOUND") {
            expired = true;
            dispatch({type:"permission.expired",permissionId});
            setActionFeedback("这个审批已失效");
            return;
          }
          throw err;
        }),
      );
      if(reply.ok && !expired)setActionFeedback(permissionReplyFeedback(decision));
    } finally {
      setSubmittingPermissions((prev) => {
        const next = { ...prev };
        delete next[permissionId];
        return next;
      });
    }
  };

  const subagentRefreshGate = new SubagentRefreshGate();
  async function refreshSubagents(sessionId: string, includeBoard = false) {
    if (!subagentRefreshGate.tryEnter(sessionId, includeBoard)) return;
    try {
      const res = await client.call<{ items: SubagentItem[]; team_board?: TeamBoard }>("session.subagents", {
        session_id: sessionId, limit: 200, ...(includeBoard ? { include_team_board: true } : {}),
      });
      if (includeBoard) setTeamBoards(prev => ({ ...prev, [sessionId]: res.team_board }));
      setSubagentsBySession(prev => ({ ...prev, [sessionId]: res.items ?? [] }));
      setSubagentCountsBySession(prev => ({ ...prev, [sessionId]: (res.items ?? []).length }));
      setSubagentListErrors(prev => { const next = { ...prev }; delete next[sessionId]; return next; });
    } catch (error) {
      if (error instanceof RpcError && (error.code === -32601 || error.code === -32007)) return;
      // 以前静默吞掉：列表退回到已加载事件拼出的部分卡片，徽标却是服务端总数 / No longer silent.
      setSubagentListErrors(prev => ({ ...prev, [sessionId]: error instanceof Error ? error.message : String(error) }));
    } finally {
      if (subagentRefreshGate.leave(sessionId) && boardPanelOpen() && state().activeSessionId === sessionId) {
        void refreshSubagents(sessionId, true);
      }
    }
  }

  let subagentFetchedKey = "";
  createEffect(() => {
    const sid = state().activeSessionId;
    if (!ready() || !sid) return;
    const key = `${state().connection.serverInstanceId ?? ""}:${sid}`;
    if (key === subagentFetchedKey) return;
    subagentFetchedKey = key;
    if (!subagentListOpen()) void refreshSubagents(sid);
  });

  // 每个事件（含流式增量）都会重算；内容没变就沿用旧数组，子代理行不再每帧重写 / Keep the old array when nothing changed so rows are not rewritten every frame.
  const activeSubagents = createMemo(() => {
    const sid = activeSessionId();
    if (!sid) return [] as SubagentItem[];
    return mergeSubagentItems(subagentsBySession()[sid] ?? [], activeEvents(), !activeRunId());
  }, [] as SubagentItem[], { equals: sameSubagentItems });

  const subagentGroups = createMemo(() => splitSubagents(activeSubagents()));
  // 用户手动展开/收起“已结束”分组后记住选择，列表更新时不再被默认值覆盖 / Remember the user's toggle so list updates don't reset it.
  const [subagentDoneOpen, setSubagentDoneOpen] = createSignal<boolean | null>(null);
  /** 徽标与列表同一口径：运行中数量 / Badge and list share one source: running children. */
  const runningSubagents = () => subagentGroups().running.length;
  /** 服务端记录的总数，列表没取全时用于提示 / Server-side total, used to flag an incomplete list. */
  const serverSubagentTotal = () => subagentCountsBySession()[activeSession()?.session_id ?? ""] ?? 0;
  const subagentCount = createMemo(() => {
    const s = activeSession();
    if (!s) return 0;
    return Math.max(activeSubagents().length, serverSubagentTotal());
  });

  const hasRunningSubagentInList = createMemo(() => subagentListOpen() && hasRunningSubagent(activeSubagents()));
  const { childView, setChildView, childTab, childHasNew, childScrolled, scrollChildBottom, switchChildTab, stoppingChild, restartChildPoll, closeChildSession, stopChildSession, openChildSession } =
    createChildSession({ client, safeRpc, state, activeSubagents });
  const childViewUnfinished = createMemo(() => {
    const cv = childView();
    return !!cv && !buildChildSessionView(cv.events).finished;
  });
  // 时间线子代理行和汇总条也要走表 / Timeline rows and the running bar tick too.
  const subagentTimerNeeded = createMemo(() => hasRunningSubagentInList() || childViewUnfinished() || runningSubagents() > 0);

  // 列表打开且有运行中的子代理时定期刷新，最新汇报才会更新 / Refresh while open with running children so latest reports update.
  createEffect(() => {
    const sid = state().activeSessionId;
    if (!sid || !hasRunningSubagentInList()) return;
    const id = visibleTimer(() => void refreshSubagents(sid), 5000);
    onCleanup(() => id());
  });

  // Keep the existing timeline poll; when the team view is visible, it also
  // refreshes billing during quota standby, even without a running child.
  const pollBehindTimeline = createMemo(() => subagentPanelPoll(!subagentListOpen(), teamBoardOpen(), runningSubagents() > 0));
  createEffect(() => {
    const sid = state().activeSessionId;
    const mode = pollBehindTimeline();
    if (!ready() || !sid || !mode) return;
    const id = visibleTimer(() => void refreshSubagents(sid, mode === "board"), 5000);
    onCleanup(() => id());
  });

  const [subagentListNow, setSubagentListNow] = createSignal(Date.now());
  createEffect(() => {
    if (!subagentTimerNeeded()) return;
    setSubagentListNow(Date.now());
    const id = visibleClock(() => setSubagentListNow(Date.now()), 1000);
    onCleanup(() => id());
  });

  const subagentLookup = createMemo(() => {
    const byChild = new Map<string, SubagentItem>();
    const byCall = new Map<string, SubagentItem>();
    for (const item of activeSubagents()) {
      if (item.child_id) byChild.set(item.child_id, item);
      if (item.call_id) byCall.set(item.call_id, item);
    }
    return { byChild, byCall };
  });
  const subagentLive: SubagentLiveInfo = {
    lookup: (childId, callId) => (childId ? subagentLookup().byChild.get(childId) : undefined) ?? (callId ? subagentLookup().byCall.get(callId) : undefined),
    now: () => subagentListNow(),
  };

  /** 打开子代理列表时重读一次 / Re-read the list whenever it opens. */
  async function loadSubagentList() {
    const sid = state().activeSessionId;
    if (!sid || !ready()) return;
    setSubagentListLoading(true);
    try {
      await refreshSubagents(sid, true);
    } finally {
      setSubagentListLoading(false);
    }
  }

  createEffect(on(() => boardPanelOpen() && ready() && state().activeSessionId, (sid) => { if (sid) void loadSubagentList(); }));
  const openSubagentList = () => {
    setInspectorTabPref("jobs");
    setInspectorOpenPref(true);
    if (panelView()?.kind === "agent") panelNav.close();
  };
  const toggleSubagentList = () => {
    if (inspectorOpenPref() && inspectorTabPref() === "jobs" && panelView()?.kind !== "agent") setInspectorOpenPref(false);
    else openSubagentList();
  };
  const toggleLedger = () => {
    if (inspectorOpenPref() && inspectorTabPref() === "ledger") setInspectorOpenPref(false);
    else openInspectorTab("ledger");
  };
  const openSubagent = (childId: string) => {
    setInspectorTabPref("jobs");
    setInspectorOpenPref(true);
    panelNav.open({ kind: "agent", childId, parentId: state().activeSessionId ?? undefined });
  };



  // 面板顶层决定正在看哪个子会话；离开详情即停轮询 / The panel top decides which child is open; leaving it stops polling.
  createEffect(() => {
    const view = panelView();
    untrack(() => {
      if (view?.kind === "agent") {
        if (childView()?.id !== view.childId) void openChildSession(view.childId, view.parentId);
      } else if (childView()) closeChildSession();
    });
  });
  createEffect(() => {
    const sid = state().activeSessionId ?? undefined;
    panelStack();
    if (sid) untrack(() => panelNav.followSession(sid));
  });

  const { loadToolContent, loadChildToolContent, loadMessageContent, loadChildMessageContent, fullMessageText } =
    createContentReaders({ client, safeRpc, state, dispatch, setChildView });

  const { reverting, setRevertTarget, setRevertMode, setRevertProblem, resetRevertReview, canUndoRevert, handleUndoRevert, RevertDialog } = createRevert({
    client, safeRpc, state, dispatch, authSession, activeSession, activeSessionId, activeArchived, activeRunId, activeEvents,
    ready, running: () => running(), isUnsupported: method => isUnsupported(method), fullMessageText, composerText, setComposerText, setActionFeedback,
  });
  const handleTogglePin = async (
    targetKind: "message" | "file_slice" | "note",
    targetId: string,
    pinned: boolean,
  ) => {
    const s = activeSession();
    if (!s) return;
    await safeRpc(() =>
      client.mutate("pin.toggle", {
        session_id: s.session_id,
        target_kind: targetKind,
        target_id: targetId,
        pinned,
      }),
    );
  };

  const defaultBaselineTier = (): Tier =>
    state().tiers.find((t) => t.tier === "med" && tierReady(t.tier))?.tier ??
    state().tiers.find((t) => tierReady(t.tier))?.tier ??
    "low";

  /** 首页选的工作目录；没选过就用第一个已知工作区 / Workspace picked on the home screen. */
  const [homeWorkspacePick, setHomeWorkspacePick] = createSignal("");
  const homeWorkspace = () => {
    const known = state().workspaces;
    const has = (id: string) => known.some((w) => w.workspace_id === id);
    return has(homeWorkspacePick()) ? homeWorkspacePick() : has("default") ? "default" : known[0]?.workspace_id ?? "default";
  };
  const createDefaultSession = async (deviceId: string) => {
    setCreating(true);
    setActionFeedback("正在新建会话…");
    try {
      return await firstSession.create(client, deviceId, {
        workspace_id: homeWorkspace(),
        title: `会话 ${Object.keys(state().sessions).length + 1}`,
        baseline_tier: defaultBaselineTier(),
        inherit_auto_selection: true,
        policy_id: "default",
      });
    } catch (err) {
      setActionFeedback(err instanceof RpcUnconfirmedError
        ? "新建会话未确认，消息未发出；连接恢复后点发送可确认原请求。"
        : "新建失败：" + explainError(err instanceof Error ? err.message : String(err)));
    } finally {
      setCreating(false);
    }
  };

  const openCreateModal = () => {
    setCreateUltra(false);
    setCreateTitle("");
    setCreateError("");
    const currentWs = activeSession()?.workspaceId;
    const known = state().workspaces;
    setCreateWsMode("existing");
    setCreateWsSelected(
      currentWs && known.some((w) => w.workspace_id === currentWs)
        ? currentWs
        : known[0]?.workspace_id ?? "default",
    );
    setCreateWsCustom("");
    setCreateModalOpen(true);
    void refreshSessionDirectory();
  };

  const handleConfirmCreateSession = async (e: Event) => {
    e.preventDefault();
    if (creating()) return;
    const built = buildCreateSessionParams({
      mode: createWsMode(),
      selectedWorkspaceId: createWsSelected(),
      customWorkspacePath: createWsCustom(),
      title: createTitle(),
      defaultTitle: `会话 ${Object.keys(state().sessions).length + 1}`,
      baselineTier: defaultBaselineTier(),
      ultra: createUltra(),
    });
    if (!built.ok) {
      setCreateError(built.error);
      return;
    }
    setCreating(true);
    setCreateError("");
    try {
      const created = await client.mutate<{ session_id?: string }>("session.create", { ...built.params, inherit_auto_selection: true });
      const sid = created?.session_id;
      if (typeof sid !== "string" || !sid.trim()) {
        setCreateError("服务端未确认创建会话，请刷新会话列表后重试");
        return;
      }
      const createdTitle = String(built.params.title ?? "");
      if (!draftSession()) composerDrafts.moveUnassigned(sid);
      setCreateModalOpen(false);
      setSessionFilter("active");
      dispatch({ type: "session.select", sessionId: sid, title: createdTitle });
      setView("chat");
      setSheet(null);
      await refreshSessionDirectory();
      setActionFeedback("已创建并进入新会话");
    } catch (err) {
      const raw = err instanceof RpcError ? `${err.method}: ${err.message}` : err instanceof Error ? err.message : String(err);
      setCreateError(explainError(raw));
    } finally {
      setCreating(false);
    }
  };

  const handleArchiveToggle = async (sess: SessionView, archive: boolean) => {
    if (archivingId()) return;
    if (archive && sess.activeRunId) {
      setActionFeedback("该会话正在运行回合，请先停止后再归档");
      return;
    }
    setArchivingId(sess.session_id);
    try {
      const res = await safeRpc(() =>
        client.mutate<{ seq?: string }>("session.update", {
          session_id: sess.session_id,
          expected_seq: sessionRevisions.next(sess.session_id, sess.lastSeq),
          patch: { archived: archive },
        }),
      );
      if (res.ok) {
        if (res.value?.seq) sessionRevisions.acknowledge(sess.session_id, res.value.seq);
        if (!archive) {
          setSessionFilter("active");
          dispatch({ type: "session.select", sessionId: sess.session_id });
        } else if (state().activeSessionId === sess.session_id) {
          const nextActive = activeSessions().find((s) => s.session_id !== sess.session_id);
          if (nextActive) {
            dispatch({ type: "session.select", sessionId: nextActive.session_id });
          }
        }
        void refreshSessionDirectory();
        setActionFeedback(archive ? "会话已归档，可在“已归档”筛选里找到" : "会话已取消归档");
      }
    } finally {
      setArchivingId(null);
    }
  };

  const requestDeleteSession = (sess: SessionView) => {
    if (sess.activeRunId) {
      setActionFeedback("该会话正在运行回合，请先停止后再删除");
      return;
    }
    if (!canManage()) {
      setActionFeedback("当前设备缺少管理（manage）权限，无法删除会话");
      return;
    }
    setDeleteTarget({
      session_id: sess.session_id,
      title: sess.title,
      lastSeq: sess.lastSeq,
    });
  };

  const confirmDeleteSession = async () => {
    const target = deleteTarget();
    if (!target || deletingSession()) return;
    setDeletingSession(true);
    try {
      const res = await safeRpc(() =>
        client.mutate<{ deleted?: boolean; seq?: string }>("session.delete", {
          session_id: target.session_id,
          expected_seq: sessionRevisions.next(target.session_id, target.lastSeq),
        }),
      );
      if (res.ok) {
        composerDrafts.forget(target.session_id);
        purgeSessionCaches(target.session_id);
        dispatch({ type: "session.deleted", sessionId: target.session_id });
        // Ensure the server receives event.subscribe([]) when deleting the last session.
        if (!state().activeSessionId && client.isConnected) {
          void safeRpc(() => client.setTimelineSession(null));
        }
        setDeleteTarget(null);
        setActionFeedback("会话已永久删除");
      } else {
        setDeleteTarget(null);
      }
    } finally {
      setDeletingSession(false);
    }
  };

  const currentTarget=():TierBindingTarget=>{
    const s=activeSession();const override=sessionChoices()[s?.session_id??""];
    if(isChoiceOverrideActive(override,s?.lastSeq))return override.target;
    if(s?.explicit_model){const slash=s.explicit_model.indexOf("/");return {provider_id:s.explicit_model.slice(0,slash),model_id:s.explicit_model.slice(slash+1),default_thinking:s.thinking??"off"};}
    const binding=state().tiers.find(t=>t.tier===(s?.baseline_tier??defaultBaselineTier()))??state().tiers[0];
    if(binding?.fallback && providerUnavailable(binding.primary.provider_id) && providerReady(binding.fallback.provider_id))return {...binding.fallback,default_thinking:s?.thinking??binding.fallback.default_thinking};
    const target=binding?.primary ?? {provider_id:"",model_id:"",default_thinking:"off" as const};
    return {...target,default_thinking:s?.thinking??target.default_thinking};
  };
  createEffect(() => {
    const s = activeSession();
    if (!s) return;
    const override = sessionChoices()[s.session_id];
    if (override && !isChoiceOverrideActive(override, s.lastSeq)) {
      setSessionChoices((prev) => {
        const next = { ...prev };
        delete next[s.session_id];
        return next;
      });
    }
  });
  const changeSession=async(patch:Record<string,unknown>,target?:TierBindingTarget)=>{
    const s=activeSession();if(!s||updatingSession())return;setUpdatingSession(true);
    try {const res=await safeRpc(()=>client.mutate<{seq:string}>("session.update",{session_id:s.session_id,expected_seq:sessionRevisions.next(s.session_id,s.lastSeq),patch}));
    if(res.ok){sessionRevisions.acknowledge(s.session_id,res.value.seq);if (!Object.hasOwn(patch, "ultra")) setSessionChoices(prev=>{const next={...prev};if(target)next[s.session_id]={target,seq:res.value.seq};else delete next[s.session_id];return next;});setUsageRefreshPending(true);setActionFeedback("会话设置已更新");}}finally{setUpdatingSession(false);}
  };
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
    const optimistic = sendingSince()[sid];
    return startedAt ?? (optimistic && optimistic > endedAt ? optimistic : null);
  });

  const isUnsupported = (method: string) =>
    isMethodUnsupported(
      state().connection.advertisedMethods,
      state().connection.unsupportedMethods,
      method,
    );

  const [finding, setFinding] = createSignal(false);
  createEffect(on([activeSessionId, view], () => setFinding(false)));
  const [historySearchSession, setHistorySearchSession] = createSignal<string | null>(null);
  const historySearchAvailable = () => !!activeSessionId() && !isUnsupported("history.search");
  const openHistorySearch = () => {
    if (ready() && historySearchAvailable()) setHistorySearchSession(activeSessionId());
  };
  createEffect(() => {
    if (historySearchSession() && (!ready() || !historySearchAvailable()
      || historySearchSession() !== activeSessionId() || view() !== "chat")) setHistorySearchSession(null);
  });
  const jumpToHistoryHit = (sessionId: string, hit: HistorySearchHit): boolean => {
    if (activeSessionId() !== sessionId || hit.archived) return false;
    const root = timelineContent();
    // 窗口化留下的占位先同步渲染成真正的消息，再滚动和高亮 / A windowed placeholder renders synchronously before scrolling and highlighting.
    const node = root ? revealMessage(root, hit.message_id) : null;
    if (!node || !node.getClientRects().length) return false;
    setHistorySearchSession(null);
    requestAnimationFrame(() => {
      if (activeSessionId() !== sessionId || !node.isConnected) return;
      node.scrollIntoView({ block: "center" });
      node.classList.add("history-jump-focus");
      setTimeout(() => node.classList.remove("history-jump-focus"), 1600);
    });
    return true;
  };

  const pendingPermissions = () => activeSession()?.pendingPermissions ?? [];
  const running = () => !!activeSession()?.activeRunId;
  const showLogin = () => isLanEntry(window.location.hostname) && !authSession() && state().connection.status !== "connected";
  const pinUnsupported = () => isUnsupported("pin.toggle");
  createEffect(() => {
    const target = buildReloadTarget();
    // Wait for the reconnected timeline first: replay may reveal an approval or an active turn.
    // Settings stays manual, including inline editors that don't use the global dirty flag.
    if (!target || !ready() || !timelineEnabled() || view() === "settings" || hasActiveModal()
      || composerComposing() || composerDrafts.hasDraft() || attachmentDrafts.hasDraft()
      || Object.keys(sendingSessions()).length || unconfirmedSends().size || creating()
      || running() || pendingPermissions().length || Object.values(submittingPermissions()).some(Boolean)
      || updatingSession() || stopInFlight()) return;
    if (claimBuildReload(target)) window.location.reload();
  });
  const shortModel = (id: string) => modelLabel(id, state().availableModels, currentTarget().provider_id).replace(/\s\(.*\)$/, "");

  onMount(() => {
    applyTheme();
    const media = typeof matchMedia === "function" ? matchMedia("(prefers-color-scheme: light)") : null;
    const onScheme = () => applyTheme();
    media?.addEventListener("change", onScheme);
    const beforeUnload = (e: BeforeUnloadEvent) => { if (settingsDirty()) { e.preventDefault(); e.returnValue = ""; } };
    window.addEventListener("beforeunload", beforeUnload);
    onCleanup(() => { media?.removeEventListener("change", onScheme); window.removeEventListener("beforeunload", beforeUnload); });
  });

  // 新的审批出现时收起弹层，保证审批卡立即可见 / Close sheets when a new approval arrives so it is visible at once.
  let lastPending = 0;
  createEffect(() => {
    const n = pendingPermissions().length;
    if (n > lastPending) {
      setSheet((s) => (s === "controls" || s === "sessions" || s === "quota" ? null : s));
      // 账本盖住页面时照旧让位给审批卡；子代理视图保留，头部给“待审批”入口 / A covering ledger yields to the approval; subagent views keep a header shortcut.
      untrack(() => { if (!docked() && ledgerOpen()) panelNav.close(); });
    }
    lastPending = n;
  });

  const selectSession = (sess: SessionView) => {
    setOpenedArchive(sess.archived ? sess.session_id : null);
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
    client, ready, approvalInboxSupported, approvalInboxOpen, currentApprovalCount,
  });
  const openInboxSession = (item: InboxSession) => {
    if (!ready() || !approvalInboxSupported() || (view() === "settings" && !leaveSettings())) return;
    if (!state().sessions[item.session_id]) {
      // An active gate may belong to a session outside the bounded sidebar directory.
      dispatch({ type: "session.directory_synced", items: [{ session_id: item.session_id, title: item.title }] });
    }
    const session = state().sessions[item.session_id];
    if (!session || session.archived) return;
    selectSession(session);
    if (panelView()) panelNav.close();
    setApprovalInboxOpen(false);
  };
  createEffect(() => {
    if (!authSession() || (ready() && !approvalInboxSupported())) setApprovalInboxOpen(false);
  });

  const { tower, towerBusy, refreshTower } = createLedgerReader({
    client, safeRpc, activeSession, ready, ledgerOpen, setSubagentCountsBySession,
  });

  const requestRename = (sess: SessionView) => {
    setRenameTarget({ session_id: sess.session_id, title: sess.title, lastSeq: sess.lastSeq });
    setRenameText(sess.title);
  };
  const confirmRename = async (e: Event) => {
    e.preventDefault();
    const target = renameTarget();
    const title = renameText().trim();
    if (!target || renaming()) return;
    if (!title) return;
    if (title === target.title) { setRenameTarget(null); return; }
    setRenaming(true);
    try {
      const res = await safeRpc(() => client.mutate<{ seq?: string }>("session.update", {
        session_id: target.session_id,
        expected_seq: sessionRevisions.next(target.session_id, target.lastSeq),
        patch: { title },
      }));
      if (res.ok) {
        if (res.value?.seq) sessionRevisions.acknowledge(target.session_id, res.value.seq);
        setRenameTarget(null);
        setActionFeedback("会话已重命名");
        void refreshSessionDirectory();
      }
    } finally {
      setRenaming(false);
    }
  };

  const waitingMeta = createMemo(() => {
    const since = waitingSince();
    if (!since) return null;
    const evs = activeEvents();
    const rid = activeRunId();
    const phase = liveBlockList().length > 0 ? null : runPhaseLabel(evs, rid);
    const act = runActivity(evs, rid, runningSubagents());
    return { since, phase, activity: act.activity, lastOutputAtMs: act.lastOutputAtMs };
  });

  const waiting = createMemo(() => {
    const meta = waitingMeta();
    if (!meta) return null;
    const now = nowMs();
    return {
      seconds: Math.max(0, Math.floor((now - meta.since) / 1000)),
      phase: meta.phase,
      activity: meta.activity,
      lastOutputSeconds: meta.lastOutputAtMs === null ? null : Math.max(0, Math.floor((now - meta.lastOutputAtMs) / 1000)),
    };
  });

  const statusLine = (elapsed = true) => {
    if (actionFeedback()) return zhOnly(actionFeedback());
    if (sending()) return "正在发送消息，等待服务端确认…";
    if (currentUnconfirmedSend()) return unconfirmedHint;
    if (!ready()) {
      if (recoveryPaused()) return "历史同步失败，自动重连已暂停";
      return state().connection.status === "connecting"
        ? "正在连接服务，连接就绪前无法发送"
        : "连接已断开，正在自动重连，重连前无法发送";
    }
    if (pendingPermissions().length > 0) return `等你批准 ${pendingPermissions().length} 项`;
    if (!running()) {
      if (routeChecking()) return ROUTE_CHECKING_HINT;
      if (checkWaitExpired() && providerAvailability(providerStatus(currentTarget().provider_id)) === "checking")
        return "登录检查超时，发送时由服务端验证";
      return activeSession() ? "空闲" : "";
    }
    // The timeline announces activity changes; do not repeat them in the composer.
    if (!elapsed) return "运行中";
    const w = waiting();
    return `运行中${w ? ` ${formatElapsed(w.seconds)}` : ""}${w?.activity ? ` · ${w.activity}` : ""}`;
  };
  const announcedStatus = createMemo(() => statusLine(false));
  /** 状态行左侧圆点的含义：琥珀 = 等你批准，青 = 运行中 / Tone of the status-line dot. */
  const statusTone = () => (!ready() || actionFeedback() || sending() ? "" : pendingPermissions().length > 0 ? " attn" : running() ? " run" : "");
  const expiringQuota = () => activeSession() ? selectExpiringQuotaWindow({ current: quotaProps().current, buckets: state().quotaBuckets, nowMs: nowMs() }) : null;

  const mobileSummary = () => {
    const s = activeSession();
    if (!s) return "未选择会话";
    const t = currentTarget();
    const tier = autoConfig()?.auto_tier && autoConfig()?.auto_tier_mode === "tier" && selection().tier_auto ? "自动" : s.baseline_tier;
    return `${tier} · ${t.model_id ? shortModel(t.model_id) : "未选模型"} · 思考：${selection().effort_auto && autoConfig()?.auto_tier ? "自动" : thinkingLabel(t.default_thinking)}`;
  };

  const canForkSession = createMemo(() =>
    ready() && !!activeSession() && supportsRpcMethod(state().connection.advertisedMethods, state().connection.unsupportedMethods, "session.fork"),
  );

  const handleForkSession = async (fromSeq?: string, label?: string) => {
    const s = activeSession();
    if (!s || forking()) return;
    if (!canForkSession()) {
      setActionFeedback("当前后端暂未开启 session.fork，请在升级后端后使用分支功能");
      return;
    }
    setForking(true);
    try {
      const baseTitle = (s.title || "会话").replace(/^⑂\s*分支：/, "");
      const title = `⑂ 分支：${baseTitle}${label ? ` (${label})` : ""}`;
      const res = await safeRpc(() => forkSessionRpc(client, {
        session_id: s.session_id,
        ...(fromSeq ? { from_seq: fromSeq } : {}),
        title,
      }));
      if (res.ok && res.value?.session_id) {
        const newId = res.value.session_id;
        setSessionFilter("active");
        dispatch({ type: "session.select", sessionId: newId, title: res.value.title ?? title });
        setView("chat");
        void refreshSessionDirectory();
        setActionFeedback(`已创建独立分支「${res.value.title ?? title}」（共享 KV-Cache 前缀）`);
      }
    } finally {
      setForking(false);
    }
  };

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
    setRevertTarget({ sessionId: s.session_id, messageId: lastUser.message_id, turn: users.length, text: lastUser.text });
  };

  const titleDetails = createMemo((): Array<[string, any]> => {
    const s = activeSession();
    if (!s) return [];
    const t = currentTarget();
    return [
      ["工作区", <span class="mono">{s.workspacePath ?? s.workspaceId ?? "default"}</span>],
      ["会话 ID", <span class="mono">{s.session_id}</span>],
      ["基准档位", s.baseline_tier],
      ["当前档位", s.active_tier],
      ["生效模型", <span class="mono">{t.provider_id || "—"} / {t.model_id || "—"}</span>],
      ["思考", thinkingLabel(t.default_thinking)],
      ["权限", policyLabel(s.policyId)],
      ["状态", running() ? "运行中" : "空闲"],
    ];
  });

  const controlsProps = () => ({
    hasSession: !!activeSession(),
    tiers: state().tiers,
    tierReady: (t: string) => tierReady(t as Tier),
    baselineTier: activeSession()?.baseline_tier,
    autoConfig: autoConfig(),
    selection: selection(),
    target: currentTarget(),
    providers: providers(),
    pool: state().availableModels,
    updating: updatingSession(),
    running: running(),
    policyId: activeSession()?.policyId,
    delivery: delivery(),
    onTier: (v: string) => void (v === "auto" ? changeSession({ auto_tier_selection: { ...selection(), tier_auto: true } }) : changeSession({ baseline_tier: v, explicit_model: null, thinking: null })),
    onModel: (picked: TierBindingTarget) => {
      // 切回某个模型时恢复本会话在它上面最后用的档位（如 Persistent），不沿用别的模型被降级后的档位。
      const key = picked.provider_id + "/" + picked.model_id;
      const t = restoreThinking(picked, activeSession()?.thinkingByModel?.[key], providers().find(p => p.provider_id === picked.provider_id), state().availableModels);
      void changeSession({ explicit_model: key, thinking: t.default_thinking }, t);
    },
    onAutoThinking: () => void changeSession({ auto_tier_selection: { ...selection(), effort_auto: true } }),
    onBaseline: (v: string) => { const s = selection(); void changeSession({ auto_tier_selection: { ...s, ...(autoConfig()?.auto_tier_mode === "tier" ? { baseline_tier: v } : { baseline_effort: v }) } }); },
    onPolicy: (v: string) => void changeSession({ policy_id: v }),
    onDelivery: setDelivery,
    onRecheck: async (id: string) => { await safeRpc(() => client.call("provider.check", { provider_id: id })); await safeRpc(refreshProviders); },
    onConfigure: () => openSettings("providers"),
  });

  const tierAutoMode = () => !!autoConfig()?.auto_tier && autoConfig()?.auto_tier_mode === "tier";
  const effortAutoMode = () => !!autoConfig()?.auto_tier && (autoConfig()?.auto_tier_mode ?? "effort") === "effort";
  const targetInvalid = () => currentProvider()?.selection_status === "provider_deleted" || currentTarget().selection_status === "provider_deleted";
  const currentWindow = createMemo(() => getSessionTimelineProjection(activeEvents()).window);
  /** 本会话最近一次运行的用量（换窗、费用字段后端暂未提供）/ Usage of the latest run in this session. */
  const lastRunUsage = createMemo(() => { let last: TurnUsageSummary | undefined; for (const u of getSessionTimelineProjection(activeEvents()).turnUsages.values()) last = u; return last; });
  const [continuing, setContinuing] = createSignal(false);
  /** 截断回合的“继续”：单独发一条，不动输入框草稿和附件 / Continue a truncated turn without touching the composer draft. */
  const sendContinue = async () => {
    const s = activeSession();
    if (!s || continuing() || running() || sending() || s.archived || currentUnconfirmedSend()) return;
    if (!ready() || isUnsupported("turn.send")) { setActionFeedback(blockedSendMessage(!ready() ? "disconnected" : "unsupported")); return; }
    const sid = s.session_id;
    setContinuing(true);
    setSendingSessions(v => acquireSendSlot(v, sid));
    try {
      await sendComposerDraft(client, { session_id: sid, expected_seq: s.lastSeq ?? sessionRevisions.next(sid, "0"), text: CONTINUE_TEXT, attachments: [], delivery: "queue" }, () => {}, randomUuid());
    } catch (err) {
      setActionFeedback("“继续”未发出：" + explainError(err instanceof Error ? err.message : String(err)));
    } finally {
      setSendingSessions(v => releaseSendSlot(v, sid));
      setContinuing(false);
    }
  };
  const contextUsage = () => selectContextUsage(activeSession()?.contextUsage, activeSession()?.contextUsageSeq, usageContext());
  const pillProps = () => ({
    target: currentTarget(),
    providers: providers(),
    pool: state().availableModels,
    tiers: state().tiers,
    tierReady: (t: string) => tierReady(t as Tier),
    tierValue: activeSession()?.baseline_tier,
    tierAuto: tierAutoMode() && selection().tier_auto,
    tierAutoEnabled: tierAutoMode(),
    thinkingAuto: effortAutoMode() && selection().effort_auto,
    thinkingAutoEnabled: effortAutoMode(),
    thinkingBaseline: selection().baseline_effort,
    disabled: !ready() || updatingSession() || running() || !activeSession(),
    invalid: targetInvalid(),
    summary: mobileSummary(),
    onModel: controlsProps().onModel,
    onThinking: (level: ThinkingLevel) => {
      const raw = currentTarget();
      const t = displayTarget(raw, providers().find(p => p.provider_id === raw.provider_id));
      const explicit = level === "persistent" || t.model_id !== raw.model_id
        ? { explicit_model: t.provider_id + "/" + t.model_id } : {};
      void changeSession({ ...explicit, thinking: level, ...(selection().effort_auto ? { auto_tier_selection: { ...selection(), effort_auto: false } } : {}) }, { ...t, default_thinking: level });
    },
    onAutoThinking: controlsProps().onAutoThinking,
    onTier: controlsProps().onTier,
    onRecheck: controlsProps().onRecheck,
    onManageModels: () => openSettings("tiers"),
    onConfigure: () => openSettings("providers"),
  });

  /** 回合进行中按最近一次真实请求和 TTL 计算缓存剩余 / During a run count from the last real request. */
  const panelCacheMs = () => {
    const s = activeSession();
    if (!running() || !s?.activeRunId) return remainingCacheMs();
    const last = lastRealRequestAtMs(s.events, s.activeRunId);
    return last === null ? remainingCacheMs() : runCacheRemainingMs(last, cacheKeepalive()?.ttl_secs ?? 300, nowMs());
  };

  const quotaProps = createMemo(() => ({
    // While a selection changes, do not label the new target with the old
    // provider's last usage sample. During a run show actual attribution.
    current: running() || currentProvider()?.provider_id === currentTarget().provider_id ? currentProvider() : null,
    order: quotaOrder,
    chatGptFast: latestChatGptFast(activeSession()?.events ?? []),
    buckets: state().quotaBuckets,
    cacheMs: panelCacheMs(),
    cacheKeepalive: cacheKeepalive(),
    cacheEvents: activeSession()?.events,
    turnRunning: running(),
    connection: state().connection.status,
    deviceId: state().connection.device?.id,
  }));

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
    autoMakefun,
    setActionFeedback,
    refreshSessionDirectory: () => refreshSessionDirectory(false),
  });

  const commandItems = createMemo<CommandPaletteItem[]>(() => {
    const items: CommandPaletteItem[] = [
      { id: "new-session", category: "操作", label: "新建会话", hint: "Ctrl+Shift+O", keywords: "new create session", onSelect: () => { if (view() === "settings" && !leaveSettings()) return; openCreateModal(); } },
      { id: "fork-session", category: "操作", label: "从当前节点 Fork 新分支", hint: "保留 KV-Cache", keywords: "fork branch session", onSelect: () => void handleForkSession(undefined, "当前节点") },
      { id: "toggle-sidebar", category: "操作", label: sidebarCollapsed() ? "展开左侧会话栏" : "收起左侧会话栏", hint: "Ctrl+B", keywords: "sidebar left", onSelect: () => setSidebarCollapsed(!sidebarCollapsed()) },
      { id: "toggle-inspector", category: "操作", label: inspectorOpenPref() ? "收起右侧检查器" : "展开右侧工作台检查器", hint: "Ctrl+J", keywords: "inspector panel right", onSelect: () => setInspectorOpenPref(!inspectorOpenPref()) },
      { id: "open-settings", category: "操作", label: view() === "settings" ? "返回对话工作台" : "打开设置中心", hint: "模型/供应商/MCP", keywords: "settings config", onSelect: () => (view() === "settings" ? void leaveSettings() : openSettings()) },
      { id: "tab-diff", category: "检查器", label: "文件变更 & 三向回退预览", hint: "Inspector · Diff", keywords: "diff revert blake3", onSelect: () => { setView("chat"); openInspectorTab("diff"); } },
      { id: "tab-context", category: "检查器", label: "上下文构成 & KV-Cache 透视", hint: "Inspector · Context", keywords: "context cache window", onSelect: () => { setView("chat"); openInspectorTab("context"); } },
      { id: "tab-jobs", category: "检查器", label: "后台作业 & 子代理树", hint: "Inspector · Jobs", keywords: "jobs daemon subagent team", onSelect: () => { setView("chat"); openInspectorTab("jobs"); } },
      { id: "tab-ledger", category: "检查器", label: "记忆账本 & Pin 约束", hint: "Inspector · Ledger", keywords: "ledger pin note tower", onSelect: () => { setView("chat"); openInspectorTab("ledger"); } },
      { id: "tab-auto", category: "检查器", label: "通用自动化工作流引擎", hint: "Inspector · Auto", keywords: "automation cron makefun", onSelect: () => { setView("chat"); openInspectorTab("auto"); } },
      { id: "theme-obsidian", category: "主题", label: "切换主题：曜石暗 (Obsidian Dark)", hint: "默认", keywords: "theme obsidian dark", onSelect: () => setThemePref("dark") },
      { id: "theme-charcoal", category: "主题", label: "切换主题：暖炭暗 (Charcoal Dark)", hint: "暖炭", keywords: "theme charcoal warm", onSelect: () => setThemePref("charcoal") },
      { id: "theme-ivory", category: "主题", label: "切换主题：纸白亮 (Ivory Light)", hint: "浅色", keywords: "theme ivory light", onSelect: () => setThemePref("light") },
    ];
    if (historySearchAvailable()) {
      items.splice(2, 0, { id: "history-search", category: "操作", label: "全局历史消息搜索", hint: "Ctrl+Shift+F", keywords: "history search", onSelect: openHistorySearch });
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
      nowMs={sidebarNowMs()}
      creating={creating()}
      offline={!ready()}
      createUnsupported={isUnsupported("session.create")}
      canManage={canManage()}
      archivingId={archivingId()}
      deleting={deletingSession()}
      filter={sessionFilter()}
      onFilter={setSessionFilter}
      onCreate={openCreateModal}
      onSelect={(s) => void selectSession(s)}
      onArchive={(s, archive) => void handleArchiveToggle(s, archive)}
      onRename={requestRename}
      onDelete={requestDeleteSession}
    />
  );

  const globalActions = () => (
    <GlobalActions
      quota={<QuotaIndicator {...quotaProps()} />}
      settingsActive={view() === "settings"}
      onSettings={() => (view() === "settings" ? void leaveSettings() : openSettings())}
    />
  );

  /** offline：断线浮层里的那一个，停止走 HTTP，不依赖消息连接 / The reconnect overlay's button stops over HTTP and stays enabled offline. */
  const stopButton = (extraClass = "", offline = false) => (
    <button type="button" class={`stop-btn ${running() ? "active" : ""} ${extraClass}`} disabled={(!offline && !ready()) || stopping() || !running() || isUnsupported("turn.interrupt")} title={!offline && !ready() ? "连接已断开，等待重新连接" : isUnsupported("turn.interrupt") ? "当前服务不支持停止" : running() ? "停止当前回合（后台子代理继续运行）" : "当前没有运行中的回合"} onClick={handleStopRun}>
      <Icon name="stop" size={14} /><span class="stop-text">{stopping() ? "正在停止…" : isUnsupported("turn.interrupt") ? "停止不可用" : "停止"}</span>
    </button>
  );

  const approvals = () => (
    <ApprovalCards items={pendingPermissions()} submitting={submittingPermissions()} unsupported={isUnsupported("permission.reply")} nowMs={nowMs()} onReply={(id, d) => void handlePermissionReply(id, d)} />
  );

  const banners = () => (
    <div class="banners">
      <Show when={buildMismatch()}><div class="banner warn" role="alert"><Icon name="alert" size={15} /><span>{zhOnly(buildMismatch())}</span><button type="button" onClick={() => window.location.reload()}>刷新网页</button></div></Show>
      <Show when={authSession() && (recoveryPaused() || (ready() && timelineFailed()))}>
        <div class="banner warn" role="alert">
          <span>{recoveryPaused() ? "多次读取历史失败，自动重连已暂停。" : "未能同步历史。"}重试只会重新连接，不会重发消息。</span>
          <button type="button" onClick={() => { setTimelineFailed(false); void connectAndBootstrap(); }}>重新连接</button>
        </div>
      </Show>
      <Show when={authSession() && !recoveryPaused() && state().connection.status !== "connected"}>
        <div class="banner thin conn" role="status"><span class={`status-dot status-${state().connection.status}`} aria-hidden="true" />
          <span>{state().connection.status === "connecting" ? "正在连接…" : "连接已断开，正在自动重连；恢复后自动补齐消息"}</span>
        </div>
      </Show>
      <Show when={!authSession() && !showLogin()}><div class="banner info" role="status"><Icon name="info" size={15} /><span>尚未登录：先配对；已配对请等待重新连接</span></div></Show>
      <Show when={view() !== "chat" && actionFeedback() && !showLogin()}><div class="banner info" role="status"><Icon name="info" size={15} /><span>{zhOnly(actionFeedback())}</span><button type="button" class="icon-btn" aria-label="关闭" onClick={() => setActionFeedback("")}><Icon name="close" size={14} /></button></div></Show>
      <Show when={pairError() && !showLogin()}><div role="alert" class="banner warn"><Icon name="alert" size={15} /><span>{zhOnly(pairError())}</span><button type="button" class="icon-btn" aria-label="关闭" onClick={() => setPairError("")}><Icon name="close" size={14} /></button></div></Show>
      <For each={state().notices}>
        {(msg, idx) => (
          <div class="banner" role="alert">
            <Icon name="info" size={15} />
            <div class="banner-text">{zhOnly(explainError(msg))}<details class="raw"><summary>原始信息</summary><pre>{msg}</pre></details></div>
            <button type="button" class="icon-btn" aria-label="关闭此提示" onClick={() => dispatch({ type: "notice.clear", index: idx() })}><Icon name="close" size={14} /></button>
          </div>
        )}
      </For>
    </div>
  );

  const ledgerCount = () => (activeSession()?.pinnedItems.length ?? 0) + (activeSession()?.ledgerNotes.length ?? 0);
  const ledgerPanel = () => {
    // Ledger can open first; discover its sibling Team tab without opening the agent list.
    const boardRevision = createMemo(() => {
      const events = activeEvents();
      for (let i = events.length - 1; i >= 0; i--) if (boardChanged(events[i].type)) return events[i].seq;
    });
    createEffect(on([activeSessionId, ready, boardRevision], ([sid, connected]) => {
      if (!sid || !connected) return;
      let current = true;
      onCleanup(() => { current = false; });
      void client.call<{ team_board?: TeamBoard }>("session.subagents", { session_id: sid, limit: 200, include_team_board: true })
        .then(({ team_board }) => {
          if (current && ledgerOpen() && state().activeSessionId === sid) setTeamBoards(prev => ({ ...prev, [sid]: team_board }));
        }).catch(() => {}); // Optional tab: a failed discovery does not affect the ledger.
    }));
    return <LedgerPanel
      session={activeSession()}
      tower={tower()}
      towerBusy={towerBusy()}
      pinUnsupported={pinUnsupported()}
      readEvidence={ready() && state().connection.advertisedMethods.includes("ledger.evidence")
        && !isUnsupported("ledger.evidence") && (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("read")
        ? address => client.call("ledger.evidence", address) : undefined}
      onRefreshTower={() => void refreshTower()}
      onTogglePin={(kind, id, pinned) => void handleTogglePin(kind, id, pinned)}
    />;
  };

  const panelAgent = () => {
    const view = panelView();
    return view?.kind === "agent" ? activeSubagents().find((child) => child.child_id === view.childId) : undefined;
  };
  const panelBoard = () => teamBoards()[state().activeSessionId ?? ""];
  const teamCount = () => panelBoard()?.cards.length ?? 0;
  const selectedPanelTab = () => {
    const tab = panelTab(panelView());
    // Keep the selected team view in history so it can follow a session whose board is still loading.
    return tab === "team" && teamCount() === 0 ? "agents" : tab;
  };
  const panelViewKey = () => { const view = panelView(); return view ? view.kind + (view.kind === "agent" ? ":" + view.childId : "") : ""; };

  const topTitle = () => (view() === "settings" ? "设置" : activeSession() ? activeSession()!.title || "未命名会话" : "Minar");

  return (
    <Show
      when={!showLogin()}
      fallback={
        <div class="login-page">
          {banners()}
          <form class="login-card" onSubmit={handlePair}>
            <div class="brand"><span class="logo" aria-hidden="true">M</span>Minar</div>
            <h1>连接到 Minar</h1>
            <p class="muted">手机请扫电脑“手机配对”页上的二维码，配对一次即可；也可以在这里输入配对码。</p>
            <Show when={pairError()}><p role="alert" class="pair-error">{zhOnly(pairError())}</p></Show>
            <input
              type="text"
              inputmode="text"
              autocapitalize="characters"
              autocomplete="one-time-code"
              spellcheck={false}
              aria-label="配对码"
              placeholder={isLanEntry(window.location.hostname) ? "手机配对码 XXXX-XXXX" : "电脑主密钥或配对码"}
              value={pairCode()}
              onInput={(e) => setPairCode(e.currentTarget.value)}
            />
            <button type="submit" class="btn-primary" disabled={pairBusy()}>{pairBusy() ? "正在配对…" : "配对并连接"}</button>
            <Show when={actionFeedback()}><p role="status" class="muted">{zhOnly(actionFeedback())}</p></Show>
          </form>
        </div>
      }
    >
      <div class={`app view-${view()}${inspectorOpenPref() && view() === "chat" ? " panel-open" : ""}${view() === "chat" && sidebarCollapsed() ? " side-collapsed" : ""}${composerFocused() ? " is-typing" : ""}`}>
        {/* 断线时已加载的会话照样能翻：只有未登录才整栏禁用，需要连接的操作各自判断 / Offline keeps loaded history browsable; only actions that need the connection are gated. */}
        <SidebarFrame authSession={authSession} ready={ready}>
          <aside class="sidebar" aria-label="会话侧栏">
            <div class="brand">
              <span class="logo" aria-hidden="true">M</span>
              <span class="brand-name">Minar</span>
              <span class="brand-ver mono">Studio v2</span>
              <span class={`status-dot status-${state().connection.status}`} role="img" aria-label={`连接：${connectionLabel(state().connection.status)}`} title={`连接：${connectionLabel(state().connection.status)}`} />
              <span class="spacer" />
              <Show when={view() === "chat"}>
                <button type="button" class="icon-btn" aria-label="全局命令面板" title="全局命令面板（Ctrl+K）" onClick={() => setCmdOpen(true)}><Icon name="search" size={15} /></button>
                <button type="button" class="icon-btn" aria-label="收起侧栏" title="收起侧栏（Ctrl+B）" onClick={() => setSidebarCollapsed(true)}><Icon name="sidebar" size={15} /></button>
              </Show>
            </div>
            <Show
              when={view() === "chat"}
              fallback={<>
                <button type="button" class="nav-item back-link" onClick={leaveSettings}><Icon name="back" /><span>返回对话</span></button>
                <SettingsNav section={settingsSection()} onSection={setSettingsSection} />
              </>}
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
              <button type="button" class="icon-btn desktop-only side-expand" aria-label="展开侧栏" title="展开侧栏（Ctrl+B）" onClick={() => setSidebarCollapsed(false)}><Icon name="sidebar" /></button>
            </Show>
            <span class={`status-dot status-${state().connection.status} mobile-only`} role="img" aria-label={`连接：${connectionLabel(state().connection.status)}`} />
            <Show when={view() === "chat" && activeSession()}>
              <span class="top-ws crumb-dir mono desktop-only" title={activeSession()?.workspacePath ?? activeSession()?.workspaceId}>{activeSession()?.workspacePath ?? activeSession()?.workspaceId ?? "default"}</span>
              <span class="crumb-sep desktop-only" aria-hidden="true">/</span>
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
              <button type="button" class="icon-btn touch approval-inbox-trigger" aria-label={`跨会话待审批${pendingBadge() ? " " + pendingBadge() + " 项" : ""}`} title="跨会话待审批"
                onClick={() => { setSheet(null); setApprovalInboxOpen(true); }}>
                <Icon name="shield" size={18} />
                <Show when={pendingBadge()}>{count => <span class="approval-badge" aria-hidden="true">{count()}</span>}</Show>
              </button>
            </Show>
            <Show when={!isLanEntry(window.location.hostname) && authSession()?.scopes.includes("manage") && authSession()?.csrf_token} keyed>
              {csrf => <PersistentCompanion csrf={csrf} />}
            </Show>
            {/* 人在设置页时，运行和待审批在顶栏提示，点一下回到对话处理 / While in Settings, runs and approvals surface here. */}
            <Show when={view() === "settings" && (running() || pendingPermissions().length > 0)}>
              <button type="button" class={`top-alert${pendingPermissions().length > 0 ? " attn" : ""}`} onClick={() => void leaveSettings()}>
                <span class="s-dot" aria-hidden="true" />
                <span class="truncate">{pendingPermissions().length > 0 ? `${pendingPermissions().length} 项等你批准` : "会话运行中"} · 回到对话</span>
              </button>
              {/* 手机上停止键紧挨着「回到对话」容易误触，窄屏只留提示，回到对话后再停 / On phones the stop key would sit against the chip; keep it to wider screens. */}
              <Show when={running()}><span class="desktop-only">{stopButton("compact")}</span></Show>
            </Show>
            <Show when={view() === "chat"}>
              <button type="button" class="top-pill desktop-only" title="全局命令面板（Ctrl+K）" onClick={() => setCmdOpen(true)}>
                <span class="mono" style={{ "font-size": "11px" }}>⌘K</span>
                <span>命令</span>
              </button>
              <Show when={activeSession()}>
                <button
                  type="button"
                  class="top-pill desktop-only"
                  disabled={!ready() || forking()}
                  title="从当前节点创建分支，共享 KV-Cache 前缀"
                  onClick={() => void handleForkSession(undefined, "当前节点")}
                >
                  <Icon name="fork" size={13} />
                  <span>{forking() ? "分支中…" : "Fork"}</span>
                </button>
              </Show>
              <Show when={historySearchAvailable()}>
                <button type="button" class="icon-btn touch" aria-label="搜索会话历史" title="搜索会话历史（Ctrl+Shift+F）" aria-keyshortcuts="Control+Shift+F Meta+Shift+F"
                  disabled={!ready()} onClick={openHistorySearch}><Icon name="search" size={17} /></button>
              </Show>
              <Show when={subagentCount() > 0}>
                <SubagentButtons running={runningSubagents()} total={subagentCount()} active={inspectorOpenPref() && inspectorTabPref() === "jobs"} onOpen={toggleSubagentList} />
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
              <button type="button" class="icon-btn touch mobile-only" aria-label="会话选项" onClick={() => setSheet("controls")}>
                <Icon name="more" size={20} />
                <Show when={pendingPermissions().length > 0}><span class="badge-dot" aria-hidden="true" /></Show>
              </button>
            </Show>
          </header>
          {banners()}

          <Show
            when={view() === "chat"}
            fallback={
              <fieldset class="auth-controls" disabled={!ready()} data-region="settings" title={!ready() ? "连接已断开，等待重新连接" : ""}>
              <Settings
                section={settingsSection()}
                onSection={setSettingsSection}
                providers={providers()}
                chatgptAction={async (method, params = {}, refreshOnComplete = false) => {
                    const value = await client.call<Record<string, unknown>>(method, params);
                    if (["chatgpt.import", "chatgpt.switch", "chatgpt.delete"].includes(method) || (refreshOnComplete && value.login_state === "complete")) await refreshProviders();
                    return value;
                  }}
                onRecheck={async (id) => { await client.call("provider.check", { provider_id: id }); await refreshProviders(); }}
                onSaveProvider={async (provider) => {
                  await client.call("provider.save", { provider });
                  await refreshProviders();
                  const p = providers().find((x) => x.provider_id === provider.id);
                  return p ? `已保存；检测：${p.available ? "可连通" : "不可用"}（${zhReason(p.reason, p.available)}），模型 ${p.models.length} 个` : "已保存；尚未取得检测结果";
                }}
                tiers={state().tiers}
                autoMakefun={autoMakefun()}
                onSaveAutoMakefun={async ({ enabled, limit, root, main_model, main_effort, subagent_model, subagent_effort }) => {
                  await client.mutate("features.set", {
                    scope: "machine", auto_makefun: { enabled, limit, root: root?.trim() || null,
                      main_model, main_effort, subagent_model, subagent_effort },
                  });
                  const saved = await client.call<{ auto_makefun: AutoMakefunSettings }>("features.get", { scope: "machine" });
                  setAutoMakefun(saved.auto_makefun);
                }}
                ultraDefaultTiers={ultraDefaultTiers()}
                onSaveUltraDefaultTiers={async tiers => {
                  await client.mutate("features.set", { scope: "machine", ultra_default_tiers: tiers });
                  setUltraDefaultTiers(tiers);
                }}
                availableModels={state().availableModels}
                features={state().features}
                activePreset={state().activePreset}
                advertisedMethods={state().connection.advertisedMethods}
                unsupportedMethods={state().connection.unsupportedMethods}
                loadClaudeChannel={async () => (await client.call<{channel:import("./ClaudeChannelSettings.tsx").ClaudeChannel}>("claude.channel.get",{})).channel}
                saveClaudeChannel={async channel => {
                  const saved = await client.call<{channel:typeof channel}>("claude.channel.set",{channel});
                  void safeRpc(refreshProviders);
                  return saved.channel;
                }}
                loadCacheKeepalive={async () => (await client.call<{config:import("./cacheKeepaliveCore.ts").CacheKeepaliveConfig}>("cache.keepalive.get",{})).config}
                saveCacheKeepalive={async config => (await client.call<{config:import("./cacheKeepaliveCore.ts").CacheKeepaliveConfig}>("cache.keepalive.set",{config})).config}
                loadQuotaAutomation={async () => (await client.call<{config:import("./QuotaAutomationSettings.tsx").QuotaAutomationConfig}>("quota.automation.get",{})).config}
                saveQuotaAutomation={async config => (await client.call<{config:import("./QuotaAutomationSettings.tsx").QuotaAutomationConfig}>("quota.automation.set",{config})).config}
                loadMcp={async () => await client.call<import("./mcpCore.ts").McpStateResponse>("mcp.get", {})}
                saveMcp={async (config) => await client.call<import("./mcpCore.ts").McpStateResponse>("mcp.set", { config })}
                reconnectMcp={async (server) => await client.call<import("./mcpCore.ts").McpStateResponse>("mcp.reconnect", server ? { server } : {})}
                pool={state().availableModels}
                listModels={async () => await client.listModels(undefined, true)}
                setModelEnabled={async (providerId, modelId, enabled) => { await client.setModelEnabled(providerId, modelId, enabled); await refreshProviders(); }}
                setProviderContextWindow={async (providerId, cw) => { await client.setProviderContextWindow(providerId, cw); await refreshProviders(); const sid = state().activeSessionId; if (sid) { const u = await client.usage(sid); applyUsage(u); } }}
                setModelContextWindow={async (providerId, modelId, cw) => { await client.setModelContextWindow(providerId, modelId, cw); await refreshProviders(); const sid = state().activeSessionId; if (sid) { const u = await client.usage(sid); applyUsage(u); } }}
                setModelMaxOutput={async (providerId, modelId, tokens) => { await client.setModelMaxOutput(providerId, modelId, tokens); await refreshProviders(); }}
                setGlobalMaxOutput={async (tokens) => { await client.mutate("features.set", { scope: "machine", default_max_output_tokens: tokens }); await refreshProviders(); }}
                globalContextWindow={globalContextWindow()}
                onSaveGlobalContextWindow={async (tokens) => { await client.mutate("features.set", { scope: "machine", global_context_window: tokens }); setGlobalContextWindow(tokens ?? 256_000); const sid = state().activeSessionId; if (sid) void safeRpc(async () => applyUsage(await client.usage(sid))); }}
                deleteProvider={async (providerId, force) => { const r = await client.deleteProvider(providerId, force); if (r.deleted) await refreshProviders(); return r; }}
                deleteDecisionKey={async (keyId) => { const s = await client.deleteDecisionKey(keyId) as DecisionSettings; setAutoConfig(s); return s; }}
                loadDecision={async () => { const s = await client.call<DecisionSettings>("decision.get", {}); setAutoConfig(s); return s; }}
                saveDecision={async (config, api_key) => { const s = await client.call<DecisionSettings>("decision.set", { config, api_key }); setAutoConfig(s); return s; }}
                workspaceId={activeSession()?.workspaceId}
                loadProjectTiers={ready() ? async (workspaceId) => {
                  const { project_tiers } = await client.call<{ project_tiers?: TierBindingInfo[] }>("tier.list", { workspace_id: workspaceId });
                  if (!project_tiers) throw new Error("project tiers unavailable");
                  return project_tiers;
                } : undefined}
                onSaveTier={async (scope, binding, workspaceId) => { await client.mutate("tier.set", buildTierSetParams(scope, binding, workspaceId)); if (scope === "machine") dispatch({ type: "tiers.updated", tiers: state().tiers.map((t) => (t.tier === binding.tier ? binding : t)) }); }}
                sessionExperiment={activeSession() ? {
                  id: activeSession()!.session_id,
                  title: activeSession()!.title,
                  editable: ready() && !activeArchived() && !running() && !sending()
                    && (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("send"),
                } : undefined}
                loadSessionExperiment={async (id) =>
                  (await client.call<{ features: { enable_mistake_notes?: boolean; enable_subagents?: boolean } }>("features.get", { scope: "session", id })).features}
                saveSessionExperiment={async (id, patch) => {
                  await client.mutate("features.set", { scope: "session", id, patch });
                }}
                onSaveFeatures={async (req, next) => {
                  if (req.kind === "preset") await client.mutate("features.set", { scope: "machine", preset: req.preset }, { dedupeKey: `features.set:preset:${req.preset}` });
                  else await client.mutate("features.set", { scope: "machine", patch: req.patch });
                  dispatch(req.kind === "preset" ? { type: "features.updated", features: next, activePreset: req.preset } : { type: "features.updated", features: next });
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
                localDrafts={ready() ? { enabled: composerDrafts.localEnabled(), set: enabled => composerDrafts.enableLocal(enabled) } : undefined}
                logout={authSession() ? <LogoutButton ready={ready()} onLogout={logoutFromSettings} /> : undefined}
              />
              </fieldset>
            }
          >
            <div class="chat-area">
              <div class={`chat-col${!activeSession() ? " is-home" : ""}`}>
                <div class="messages-scroll" ref={el => { lastTimelineScrollTop = el.scrollTop; setTimelineContainer(el); }} onScroll={e => {
                  const top = e.currentTarget.scrollTop;
                  const movingUp = top < lastTimelineScrollTop;
                  lastTimelineScrollTop = top;
                  if (!finding() && movingUp && top < 96) void loadOlderHistory();
                }}>
                  <div class="timeline-content col" ref={setTimelineContent}>
                    <Show when={backgroundJobs().length > 0}>
                      <details class="fold" aria-label="后台作业">
                        <summary>后台作业（{backgroundJobs().filter(job => job.state === "running").length} 个正在运行）</summary>
                        <ul><For each={backgroundJobs()}>{job => <li><strong>{String(job.command_summary ?? job.kind ?? "作业")}</strong> · {backgroundJobState(String(job.state))}<code> {String(job.job_id)}</code><Show when={typeof job.output_summary === "string" && job.output_summary}><pre>{String(job.output_summary)}</pre></Show></li>}</For></ul>
                      </details>
                    </Show>
                    <Show when={activeSession()?.historyBeforeSeq}>
                      <button type="button" class="btn-secondary" disabled={!ready() || olderLoading()} onClick={() => void loadOlderHistory()}>
                        {olderLoading() ? "正在加载更早的回合…" : "加载更早的回合"}
                      </button>
                    </Show>
                    <ToolContentReader.Provider value={loadToolContent}>
                    <ChildSessionOpener.Provider value={openSubagent}>
                    <SubagentLive.Provider value={subagentLive}>
                    <MessageList
                      finding={finding()} onCloseFind={() => setFinding(false)}
                      session={activeSession()}
                      home={<div class="home">
                        <p class="home-title">今天做点什么？</p>
                        <p class="muted">选好工作目录，直接在下面说要做的事，发送后自动新建会话。</p>
                        <div class="home-row">
                          <Select ariaLabel="工作目录" width={360} value={homeWorkspace()} onChange={setHomeWorkspacePick}
                            options={state().workspaces.map((ws) => ({ value: ws.workspace_id, label: workspaceOptionLabel(ws) }))} />
                          <button type="button" class="btn-ghost btn-sm" disabled={!ready() || creating() || isUnsupported("session.create")} onClick={openCreateModal}>填标题或其他目录…</button>
                        </div>
                      </div>}
                      turnQuotaReadings={turnQuotaBySession()[activeSession()?.session_id ?? ""]}
                      showTurnQuota={state().features.enable_turn_quota !== false && activeSession()?.turnQuotaEnabled !== false}
                      live={liveBlockList()}
                      loading={historyLoading()}
                      noProvider={ready() && catalogState() === "loaded" &&
                        !providers().some(p => ["checking", "unknown"].includes(providerAvailability(p))) &&
                        !state().tiers.some(t => tierReady(t.tier))}
                      waiting={waiting()}
                      idleNote={idleBackgroundNote(running(), runningSubagents())}
                      unsupported={isUnsupported}
                      onConfigure={() => openSettings("providers")}
                      onPin={(id, pinned) => void handleTogglePin("message", id, pinned)}
                      onFork={(msg) => void handleForkSession(msg.seq, msg.seq ? `#${msg.seq}` : undefined)}
                      onRevert={(msg, turn) => { resetRevertReview(); setRevertMode("context_only"); setRevertProblem(""); setRevertTarget({ sessionId: msg.session_id, messageId: msg.message_id, turn, text: msg.text }); }}
                      onLoadFull={(msg) => loadMessageContent(msg.session_id, msg.message_id)}
                      onLoadReasoning={(msg) => loadMessageContent(msg.session_id, msg.message_id, "reasoning")}
                      onShowReceipt={canReadReceipt() ? openReceipt : undefined}
                      onSkipPrefetch={(sessionId, callId) => safeRpc(() => client.mutate("prefetch.skip", { session_id: sessionId, call_id: callId }))}
                      onCancelInput={queueWithdrawalEnabled() ? cancelQueuedInput : undefined}
                      onRestoreWithdrawn={restoreWithdrawnDraft}
                      onRestoreFailed={!activeArchived() && !running() && !currentUnconfirmedSend() ? restoreWithdrawnDraft : undefined}
                      onFeedback={setActionFeedback}
                      onContinue={() => void sendContinue()}
                      continueBusy={continuing() || sending() || !ready()}
                      offline={!!authSession() && !ready()}
                    />
                    </SubagentLive.Provider>
                    </ChildSessionOpener.Provider>
                    </ToolContentReader.Provider>
                  </div>
                </div>
                <div class="composer-dock col">
                  <Show when={canUndoRevert()}>
                    <div class="revert-undo" role="status">
                      <span>已回退对话上下文，发送下一条消息前可以撤销。</span>
                      <button type="button" class="btn-secondary" disabled={!ready() || reverting()} onClick={() => void handleUndoRevert()}>{reverting() ? "撤销中…" : "撤销回退"}</button>
                    </div>
                  </Show>
                  <Composer
                    approval={approvals()}
                    attachments={<AttachmentPicker part="drafts" items={attachmentDrafts.items()} onFiles={attachmentDrafts.add} onRemove={attachmentDrafts.remove} onRetry={attachmentDrafts.retry} notice={imageNotice()}/>}
                    attachButton={<AttachmentPicker part="button" items={attachmentDrafts.items()} onFiles={attachmentDrafts.add} onRemove={attachmentDrafts.remove} onRetry={attachmentDrafts.retry}/>}
                    hasAttachments={attachmentDrafts.items().length>0}
                    attachmentsReady={attachmentDrafts.ready()}
                    onFiles={attachmentDrafts.add}
                    text={composerText()}
                    onText={setComposerText}
                    onCompositionChange={setComposerComposing}
                    onSubmit={handleSendTurn}
                    onFocus={() => { setComposerFocused(true); warmDecision(); }}
                    onBlur={() => setComposerFocused(false)}
                    sending={sending()}
                    retrySend={!!currentUnconfirmedSend()}
                    disconnected={!ready()}
                    onBlockedSend={(reason) => setActionFeedback(blockedSendMessage(reason))}
                    sendUnsupported={!ready() || isUnsupported("turn.send")}
                    routeChecking={routeChecking()}
                    running={running()}
                    delivery={delivery()}
                    onDelivery={setDelivery}
                    stopping={stopping()}
                    stopUnsupported={isUnsupported("turn.interrupt")}
                    onStop={() => void handleStopRun()}
                    ultra={activeSession() ? {
                      enabled: activeSession()?.ultra === true,
                      disabled: !ready() || updatingSession() || isUnsupported("session.update"),
                      onToggle: () => void changeSession({ ultra: activeSession()?.ultra !== true }),
                    } : undefined}
                    left={<Show when={activeSession()}><PermissionTag policyId={activeSession()?.policyId} disabled={!ready() || updatingSession()} onPolicy={controlsProps().onPolicy} /></Show>}
                    right={<Show when={activeSession()}><ModelThinkingPill {...pillProps()} /></Show>}
                  />
                  {/* 状态行：上下文用量在最左，离停止键远；右侧是到期额度和手机上的额度入口 / Status line; context sits far from Stop. */}
                  <div class="composer-status">
                    <Show when={activeSession()}>
                      <ContextMeter window={currentWindow()} run={running() ? undefined : lastRunUsage()} usage={contextUsage() ?? { context_tokens: null, context_window: null, used_percent: null, source: "none", provider_id: currentTarget().provider_id, model_id: currentTarget().model_id, observed_at_ms: 0 }} onClick={() => openInspectorTab("context")} />
                    </Show>
                    <span class={`status-live${statusTone()}`} aria-hidden="true">{statusLine()}</span>
                    <span class="sr-only" role="status">{announcedStatus()}</span>
                    <Show when={ready() && !isUnsupported("session.get") ? activeSessionId() : null} keyed>{sid =>
                      <SessionConstraintCard
                        routeKind={catalogState() === "loaded" && !targetInvalid() ? providerStatus(currentTarget().provider_id)?.kind : undefined}
                        canManage={canManage() && (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("send")}
                        canEdit={canManage() && !activeArchived() && !running() && !sending() && !isUnsupported("session.update")}
                        load={() => client.call("session.get", { session_id: sid })}
                        save={async (expected_seq, text) => {
                          const out = await client.mutate<{ seq: string }>("session.update", {
                            session_id: sid, expected_seq, patch: constraintPatch(text),
                          });
                          sessionRevisions.acknowledge(sid, out.seq);
                        }}
                      />
                    }</Show>
                    <Show when={subagentCount() > 0}>
                      <button type="button" class="status-link" aria-pressed={subagentListOpen()} title="打开子代理面板（Ctrl+J）" onClick={toggleSubagentList}>
                        {runningSubagents() > 0 ? `${runningSubagents()} 个子代理运行中` : `${subagentCount()} 个子代理`}
                      </button>
                    </Show>
                    <span class="spacer" />
                    <Show when={expiringQuota()}>{(ex) => (
                      <QuotaExpiry expiring={ex()} nowMs={nowMs()} />
                    )}</Show>
                    <button type="button" class="status-link mobile-only" onClick={() => setSheet("quota")}>额度</button>
                  </div>
                </div>
              </div>
              <WorkbenchInspector
                open={inspectorOpenPref()}
                docked={docked()}
                tab={inspectorTabPref()}
                onTab={(tab) => openInspectorTab(tab)}
                onClose={() => { setInspectorOpenPref(false); if (panelView()) panelNav.close(); }}
                ready={ready()}
                session={activeSession()}
                diffFiles={inspectorData.diffFiles()}
                onOpenRevertPreview={activeSession()?.messages.some((m) => m.role === "user") ? openLatestRevertPreview : undefined}
                contextUsage={contextUsage() ?? null}
                currentWindow={currentWindow()}
                lastRunUsage={lastRunUsage()}
                cacheMs={panelCacheMs()}
                cacheKeepalive={cacheKeepalive()}
                turnRunning={running()}
                activeModelLabel={currentTarget().model_id ? `${shortModel(currentTarget().model_id)} · ${thinkingLabel(currentTarget().default_thinking)}` : undefined}
                jobs={inspectorData.jobs()}
                daemons={inspectorData.daemons()}
                daemonLogs={inspectorData.daemonLogs()}
                onCloseDaemonLogs={() => inspectorData.setDaemonLogs(null)}
                jobsLoading={inspectorData.jobsLoading()}
                onRefreshJobs={() => { void inspectorData.refreshJobsAndDaemons(); void loadSubagentList(); }}
                canCancelJob={inspectorData.capabilities.jobCancel()}
                onCancelJob={(id) => void inspectorData.cancelJob(id)}
                canControlDaemon={inspectorData.capabilities.daemonControl()}
                onControlDaemon={(dm, act) => void inspectorData.controlDaemon(dm, act)}
                subagentCount={subagentCount()}
                runningSubagents={runningSubagents()}
                showingAgentDetail={panelView()?.kind === "agent" && !!childView()?.id}
                agentDetailTitle={panelAgent()?.name || "子代理"}
                onBackFromAgentDetail={() => panelNav.back()}
                subagentView={
                  <Show
                    when={panelView()?.kind === "agent" && childView()?.id}
                    fallback={
                      <Show when={state().activeSessionId} keyed>{(sid) => (
                        <>
                          <Show when={teamCount() > 0}>
                            <TeamCards board={panelBoard()} sessionId={sid as string} />
                          </Show>
                          <SubagentList
                            sessionId={sid as string}
                            items={activeSubagents()}
                            board={panelBoard()}
                            events={activeEvents()}
                            loading={subagentListLoading()}
                            error={subagentListErrors()[sid as string]}
                            serverTotal={serverSubagentTotal()}
                            onRetry={ready() ? loadSubagentList : undefined}
                            now={subagentListNow()}
                            doneOpen={subagentDoneOpen()}
                            onDoneToggle={setSubagentDoneOpen}
                            onOpen={(item) => openSubagent(item.child_id)}
                            memory={listMemory}
                          />
                        </>
                      )}</Show>
                    }
                  >
                    <Show when={childView()?.id} keyed>{(id) => (
                      <SubagentDetail
                        view={childView()!}
                        item={activeSubagents().find((child) => child.child_id === id)}
                        tab={childTab()}
                        now={subagentListNow()}
                        onTab={switchChildTab}
                        onScroll={childScrolled}
                        showLatest={childHasNew()}
                        onLatest={scrollChildBottom}
                        onShowAll={() => panelNav.back()}
                        readTool={loadChildToolContent}
                        readMessage={loadChildMessageContent}
                        footer={(isRunningChild) => <>
                          <Show when={isRunningChild && childView()?.parentId && !isUnsupported("session.subagent_stop")}>
                            <button type="button" class="btn-danger-ghost btn-sm" disabled={!ready() || stoppingChild() === id} onClick={() => void stopChildSession(childView()!.parentId!, id as string)}>停止子代理</button>
                          </Show>
                          <button type="button" class="btn-secondary btn-sm" disabled={childView()?.loading} onClick={() => void openChildSession(id as string, childView()?.parentId)}>刷新</button>
                        </>}
                      />
                    )}</Show>
                  </Show>
                }
                ledgerCount={ledgerCount()}
                canUpdateLedger={inspectorData.capabilities.ledgerUpdate()}
                onAddLedgerNote={(kind, content, pin) => inspectorData.addLedgerNote(kind, content, pin)}
                onUpdateLedgerNoteStatus={(id, st) => void inspectorData.updateLedgerNoteStatus(id, st)}
                onDeleteLedgerNote={(id) => void inspectorData.deleteLedgerNote(id)}
                ledgerView={ledgerPanel()}
                automations={inspectorData.automations()}
                autoLoading={inspectorData.autoLoading()}
                canSaveAutomation={inspectorData.capabilities.automationSave()}
                canDeleteAutomation={inspectorData.capabilities.automationDelete()}
                canRunAutomation={inspectorData.capabilities.automationRun()}
                onRefreshAutomations={() => void inspectorData.refreshAutomations()}
                onSaveAutomation={(input) => inspectorData.saveAutomation(input)}
                onDeleteAutomation={(id) => void inspectorData.deleteAutomation(id)}
                onRunAutomation={(id) => void inspectorData.runAutomation(id)}
                onOpenAutomationSettings={() => openSettings("advanced")}
                busyAction={inspectorData.busyAction()}
              />
            </div>
          </Show>

          {/* 手机底部导航：对话、会话、检查器、设置；输入时让位给键盘 / Phone bottom navigation; hidden while typing. */}
          <nav class="bottom-nav" aria-label="主导航">
            <button type="button" class="bottom-nav-item" aria-current={view() === "chat" && !sheet() && !inspectorOpenPref() ? "page" : undefined}
              onClick={() => { if (view() === "settings") { if (!leaveSettings()) return; } setSheet(null); setInspectorOpenPref(false); if (panelView()) panelNav.close(); }}>
              <Icon name="chat" size={19} /><span>对话</span>
            </button>
            <button type="button" class="bottom-nav-item" aria-current={sheet() === "sessions" ? "page" : undefined} onClick={() => setSheet(sheet() === "sessions" ? null : "sessions")}>
              <Icon name="menu" size={19} /><span>会话</span>
            </button>
            <Show when={subagentCount() > 0} fallback={
              <button type="button" class="bottom-nav-item" disabled={view() !== "chat"} aria-current={inspectorOpenPref() ? "page" : undefined} onClick={() => { setSheet(null); toggleLedger(); }}>
                <Icon name="ledger" size={19} /><span>检查器</span><Show when={ledgerCount() > 0}><span class="bottom-nav-count">{ledgerCount()}</span></Show>
              </button>
            }>
              <button type="button" class="bottom-nav-item" disabled={view() !== "chat"} aria-current={inspectorOpenPref() && inspectorTabPref() === "jobs" ? "page" : undefined} onClick={() => { setSheet(null); toggleSubagentList(); }}>
                <Icon name="agents" size={19} /><span>作业</span><Show when={runningSubagents() > 0}><span class="bottom-nav-count is-live">{runningSubagents()}</span></Show>
              </button>
            </Show>
            <button type="button" class="bottom-nav-item" aria-current={view() === "settings" ? "page" : undefined} onClick={() => (view() === "settings" ? void leaveSettings() : openSettings())}>
              <Icon name="gear" size={19} /><span>设置</span>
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
              <Show when={subagentCount() > 0}>
                <button type="button" class="sheet-row link" onClick={() => { setSheet(null); openSubagentList(); }}>
                  <span class="sheet-k">子代理</span><span class="sheet-v muted">{runningSubagents()} 个运行中 · 共 {subagentCount()} 个 <Icon name="chevron" size={15} /></span>
                </button>
              </Show>
              <button type="button" class="sheet-row link" onClick={() => { setSheet(null); openInspectorTab("ledger"); }}>
                <span class="sheet-k">账本</span><span class="sheet-v muted">{ledgerCount()} 项 <Icon name="chevron" size={15} /></span>
              </button>
              <button type="button" class="sheet-row link" onClick={() => setSheet("quota")}>
                <span class="sheet-k">额度与缓存</span>
                <span class="sheet-v muted">{connectionLabel(state().connection.status)} <Icon name="chevron" size={15} /></span>
              </button>
              <Show when={activeSession()}>
                <details class="sheet-details">
                  <summary>会话详情</summary>
                  <div class="quota-details"><For each={titleDetails()}>{([k, v]) => <div class="kv"><span>{k}</span><b class="kv-v wrap">{v}</b></div>}</For></div>
                </details>
              </Show>
            </Sheet>
          </Show>
          <Show when={sheet() === "quota"}>
            <Sheet title="额度与缓存" onBack={() => setSheet("controls")} onClose={() => setSheet(null)}><QuotaDetails {...quotaProps()} /></Sheet>
          </Show>
        </fieldset>

        <Show when={fileDragging()}>
          <div class="drop-overlay" aria-hidden="true"><div class="drop-card"><Icon name="plus" size={20} /><span>松开即可添加为附件</span></div></div>
        </Show>
        <Show when={shownReceipt()} keyed>{shown =>
          <RunReceiptDialog sessionId={shown.sessionId} runId={shown.runId} client={client}
            onClose={() => setShownReceipt(undefined)} />
        }</Show>
        <Show when={approvalInboxOpen()}>
          <ApprovalInbox client={client} ready={ready()} onOpen={openInboxSession} onClose={() => setApprovalInboxOpen(false)} />
        </Show>

        {/* Stop uses HTTP and must not inherit the timeline's offline fieldset. */}
        <Show when={authSession() && !ready() && running()}>
          <div class="reconnect-stop" role="group" aria-label="断线停止">
            <span>消息连接正在恢复，仍可停止当前回合</span>
            {stopButton("", true)}
          </div>
        </Show>

        <Show when={historySearchSession()} keyed>{sid =>
          <HistorySearchDialog sessionId={sid}
            sessions={[...activeSessions(), ...archivedSessions()].map(({session_id,title}) => ({session_id,title}))} client={client} onClose={() => setHistorySearchSession(null)}
            onJump={hit => jumpToHistoryHit(sid, hit)} />
        }</Show>

        <CommandPalette open={cmdOpen()} items={commandItems()} onClose={() => setCmdOpen(false)} />

        <CreateSessionDialog
          open={createModalOpen()}
          creating={creating()}
          title={createTitle()}
          onTitle={setCreateTitle}
          wsMode={createWsMode()}
          onWsMode={setCreateWsMode}
          wsSelected={createWsSelected()}
          onWsSelected={setCreateWsSelected}
          wsCustom={createWsCustom()}
          onWsCustom={setCreateWsCustom}
          workspaces={state().workspaces}
          ultra={createUltra()}
          onUltra={setCreateUltra}
          error={createError()}
          onClearError={() => setCreateError("")}
          onClose={() => setCreateModalOpen(false)}
          onSubmit={(e) => void handleConfirmCreateSession(e)}
        />

        <DeleteSessionDialog
          target={deleteTarget()}
          deleting={deletingSession()}
          onClose={() => setDeleteTarget(null)}
          onConfirm={() => void confirmDeleteSession()}
        />

        <RenameSessionDialog
          open={!!renameTarget()}
          text={renameText()}
          renaming={renaming()}
          onText={setRenameText}
          onClose={() => setRenameTarget(null)}
          onSubmit={(e) => void confirmRename(e)}
        />

        <RevertDialog />
      </div>
    </Show>
  );
}

export default App;

/** 子代理列表结构相等（条目少，逐项比较序列化结果）/ Structural equality for the small subagent list. */
function sameSubagentItems(a: readonly SubagentItem[], b: readonly SubagentItem[]): boolean {
  return a.length === b.length && a.every((item, i) => item === b[i] || JSON.stringify(item) === JSON.stringify(b[i]));
}
