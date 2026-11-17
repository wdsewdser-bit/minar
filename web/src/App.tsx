import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import {formatCountdown,formatQuotaPool} from "./usageCore.ts";
import { Devices } from "./Devices.tsx";
import { Settings } from "./Settings.tsx";
import { AuthGeneration, SessionRevisions, permissionReplyFeedback, requireCookie, confirmedRevert, singleFlight } from "./interactionCore.ts";
import { Providers } from "./Providers.tsx";
import { ModelChoice } from "./ModelChoice.tsx";
import { Thinking } from "./Thinking.tsx";
import { Markdown } from "./Markdown.tsx";
import { ToolActivity } from "./ToolActivity.tsx";
import { toolEventsForMessage } from "./toolTimeline.ts";
import { followTimeline } from "./followScroll.ts";
import {buildWarning,webCommit} from "./buildVersion.ts";
import { explainError, modelMismatch, type ProviderStatus } from "./providerCore.ts";
import { makeDecisionWarmer, type DecisionSettings } from "./decisionCore.ts";
import type { Tier, TierBindingTarget } from "./types.ts";
import {
  HarnessRpcClient,
  RpcError,
  bootstrapSessionSubscription,
  fetchAuthSession,
  sendComposerDraft,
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
  isMethodUnsupported,
  missingSessionIds,
  directorySessionIds,
  partitionSessions,
  sessionDirectoryId,
  shortWorkspaceLabel,
  workspaceOptionLabel,
  backendNotices,
  runPhaseLabel,
} from "./state.tsx";
import type {
  AuthSessionInfo,
  FeaturePreset,
  HarnessFeatures,
  PermissionDecision,
  QuotaBucketStatus,
  RevertMode,
  SessionDirectoryItem,
  SessionView,
  TierBindingInfo,
  WorkspaceInfo,
} from "./types.ts";


export function App() {
  const { state, dispatch } = createAppStore();
  const [usageRefreshPending, setUsageRefreshPending] = createSignal(false);
  const [view, setView] = createSignal<"chat" | "settings" | "devices" | "providers">("chat");
  const [authSession, setAuthSession] = createSignal<AuthSessionInfo | null>(null);
  const [pairCode, setPairCode] = createSignal("");
  const [pairError, setPairError] = createSignal("");
  const [pairBusy, setPairBusy] = createSignal(false);
  const authGeneration=new AuthGeneration();
  const [buildMismatch,setBuildMismatch]=createSignal("");
  onMount(()=>{void fetch("/healthz",{cache:"no-store"}).then(r=>r.json()).then(info=>setBuildMismatch(buildWarning(webCommit,info.backend_commit))).catch(()=>setBuildMismatch("构建版本检查失败 / Build version check failed"));});
  const [actionFeedback,setActionFeedback]=createSignal("");
  let timelineContainer:HTMLDivElement|undefined;
  const attachTimeline=(content:HTMLDivElement)=>{onMount(()=>{if(timelineContainer){const cleanup=followTimeline(timelineContainer,content);onCleanup(cleanup);}});};
  const [stopping,setStopping]=createSignal(false);
  const [updatingSession,setUpdatingSession]=createSignal(false);
  const ready = () => !!authSession() && state().connection.status === "connected";
  const [composerText, setComposerText] = createSignal("");
  const [autoConfig,setAutoConfig]=createSignal<DecisionSettings>();
  createEffect(()=>{if(ready())void client.call<DecisionSettings>("decision.get",{}).then(setAutoConfig).catch(()=>{});});
  const selection=()=>activeSession()?.auto_tier_selection??{tier_auto:false,effort_auto:false,baseline_tier:activeSession()?.baseline_tier??"med",baseline_effort:activeSession()?.thinking??"medium"};
  const [delivery, setDelivery] = createSignal<"queue" | "steer">("queue");
  const [targetCheckpointId, setTargetCheckpointId] = createSignal("");
  const [showSessionsMobile, setShowSessionsMobile] = createSignal(false);
  const [showPinMobile, setShowPinMobile] = createSignal(false);
  const [tower, setTower] = createSignal<{ sessionId: string; revision: string; text: string } | null>(null);
  const [submittingPermissions, setSubmittingPermissions] = createSignal<Record<string, boolean>>({});
  const [nowMs, setNowMs] = createSignal(Date.now());
  const [providers,setProviders]=createSignal<ProviderStatus[]>([]);
  const [creating,setCreating]=createSignal(false);
  const [createModalOpen, setCreateModalOpen] = createSignal(false);
  const [createTitle, setCreateTitle] = createSignal("");
  const [createWsMode, setCreateWsMode] = createSignal<"existing" | "custom">("existing");
  const [createWsSelected, setCreateWsSelected] = createSignal("default");
  const [createWsCustom, setCreateWsCustom] = createSignal("");
  const [createError, setCreateError] = createSignal("");
  const [sessionTab, setSessionTab] = createSignal<"active" | "archived">("active");
  const [archivingId, setArchivingId] = createSignal<string | null>(null);
  const [deleteTarget, setDeleteTarget] = createSignal<{ session_id: string; title: string; lastSeq: string } | null>(null);
  const [deletingSession, setDeletingSession] = createSignal(false);
  const [sendingSince,setSendingSince]=createSignal<Record<string,number>>({});
  const sessionRevisions=new SessionRevisions();
  const [sessionChoices,setSessionChoices]=createSignal<Record<string,TierBindingTarget>>({});
  const providerReady=(id:string)=>providers().some(p=>p.provider_id===id && p.available);
  const tierReady=(tier:Tier)=>{const t=state().tiers.find(t=>t.tier===tier);return !!t && (providerReady(t.primary.provider_id)||!!t.fallback&&providerReady(t.fallback.provider_id));};
  const refreshProviders=async()=>{const res=await client.call<{items:ProviderStatus[]}>("provider.list",{});setProviders(res.items);const tiers=await client.call<{tiers:TierBindingInfo[];available_models:any[]}>("tier.list",{});dispatch({type:"tiers.updated",tiers:tiers.tiers,availableModels:tiers.available_models});};

  const wsUrl = () => {
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${window.location.host}/rpc`;
  };

  // 首次连接不放“重连后对账”，只有真正的重连才补会话 / Only a real reconnect triggers a directory reconcile.
  let connectedBefore = false;

  const client = new HarnessRpcClient({
    url: typeof window !== "undefined" ? wsUrl() : "ws://127.0.0.1:8787/rpc",
    onStatusChange: (status, detail) => {
      dispatch({ type: "connection.status", status, error: detail ?? null });
      if (status === "connected") {
        // 重连成功后再对一次目录，补上离线期间新建的会话 / Re-list after a reconnect to catch sessions created offline.
        if (connectedBefore) void refreshSessionDirectory();
        connectedBefore = true;
      }
    },
    onInitialized: (init) => {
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
          dispatch({ type: "baseline.commit", baseline: note.baseline, logEpoch: note.logEpoch });
          {
            // 切点前发布的目录事件只在 baseline 里出现一次 / Directory events before the cut appear only here.
            const found = directorySessionIds(note.baseline.timeline, (id) => client.isSessionTracked(id));
            if (found.length > 0) void safeRpc(() => client.addSessions(found));
          }
          break;
        case "event": {
          if(note.event.type==="run.started" && note.event.stream_id===state().activeSessionId)setActionFeedback("");
          if(note.event.type==="run.finished" && note.event.stream_id===state().activeSessionId)setActionFeedback(prev=>/正在收尾|finalizing/.test(prev)?"已停止 / Stopped":prev);
          dispatch({ type: "event.received", event: note.event });
          if(note.event.type==="provider.warning" || note.event.type==="run.finished")void safeRpc(refreshProviders);
          if(note.event.type==="run.finished")setUsageRefreshPending(true);
          if (note.event.type === "session.deleted" && typeof note.event.data?.session_id === "string") {
            client.removeSessions([note.event.data.session_id]);
          }
          // session.listed（global）与 session.created 都能带出新会话 id / Both directory events yield a new id.
          const newSid = sessionDirectoryId(note.event);
          if (newSid && !client.isSessionTracked(newSid)) {
            void safeRpc(() => client.addSessions([newSid]));
          }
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
          dispatch({
            type: "watermark.update",
            cursor: {
              subscription_key: note.subscriptionKey,
              log_epoch: note.logEpoch,
              gseq: note.gseq,
            },
          });
          break;
        case "server.warning":
          if (note.warning?.code === "SESSION_REVOKED") {
            setAuthSession(null);
            dispatch({
              type: "notice.push",
              message:
                "设备已被撤销或已过期，请重新配对 / Device revoked or expired, please pair again",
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

  /** 重连成功后对一次会话目录，补上离线期间新建的会话并同步归档/排序状态与工作区列表 / Reconcile directory and workspaces. */
  async function refreshSessionDirectory(): Promise<void> {
    const res = await safeRpc(() =>
      client.call<{ items?: SessionDirectoryItem[]; workspaces?: WorkspaceInfo[] }>("session.list", {}),
    );
    if (!res.ok) return;
    const items = Array.isArray(res.value?.items) ? res.value.items : [];
    const workspaces = Array.isArray(res.value?.workspaces) ? res.value.workspaces : undefined;
    if (items.length > 0 || (workspaces && workspaces.length > 0)) {
      dispatch({ type: "session.directory_synced", items, workspaces });
    }
    const listed = items.map((item) => String(item?.session_id ?? ""));
    const missing = missingSessionIds(listed, (id) => client.isSessionTracked(id));
    if (missing.length > 0) {
      await safeRpc(() => client.addSessions(missing));
    }
  }

  async function safeRpc<T>(
    fn: () => Promise<T>,
  ): Promise<{ ok: true; value: T } | { ok: false }> {
    try {
      const value = await fn();
      return { ok: true, value };
    } catch (err) {
      if (err instanceof RpcError && err.isCapabilityUnsupported) {
        return { ok: false };
      }
      dispatch({
        type: "notice.push",
        message: err instanceof RpcError ? `${err.method}: ${err.message}` : err instanceof Error ? err.message : String(err),
      });
      return { ok: false };
    }
  }

  async function connectAndBootstrap() {
    try {
      await client.connect();
      let listedItems: SessionDirectoryItem[] = [];
      let listedWorkspaces: WorkspaceInfo[] | undefined;
      let listSupported = true;
      try {
        const listed = await client.call<{ items?: SessionDirectoryItem[]; workspaces?: WorkspaceInfo[] }>("session.list", {});
        listedItems = Array.isArray(listed?.items) ? listed.items : [];
        listedWorkspaces = Array.isArray(listed?.workspaces) ? listed.workspaces : undefined;
      } catch (err) {
        if (err instanceof RpcError && err.isCapabilityUnsupported) {
          listSupported = false;
        } else {
          dispatch({
            type: "notice.push",
            message: err instanceof Error ? err.message : String(err),
          });
        }
      }
      if (listedItems.length > 0 || (listedWorkspaces && listedWorkspaces.length > 0)) {
        dispatch({ type: "session.directory_synced", items: listedItems, workspaces: listedWorkspaces });
      }
      if (listedItems.length > 0) {
        const ids = listedItems.map((i) => i.session_id).filter(Boolean);
        await client.subscribe(ids, true);
      } else {
        await bootstrapSessionSubscription(client, (err) => {
          dispatch({
            type: "notice.push",
            message: err instanceof Error ? err.message : String(err),
          });
        });
      }
      await safeRpc(refreshProviders);
      if (listSupported && listedItems.length === 0 && state().tiers.some((t) => tierReady(t.tier))) {
        await createDefaultSession();
      }
      // 检测可选业务方法 / Probe optional business queries; CAPABILITY_UNSUPPORTED is handled gracefully
      await safeRpc(async () => {
        const tiersRes = await client.call<{
          tiers: TierBindingInfo[];
          available_models: any[];
        }>("tier.list", {});
        if (tiersRes?.tiers) {
          dispatch({
            type: "tiers.updated",
            tiers: tiersRes.tiers,
            availableModels: tiersRes.available_models,
          });
        }
      });
      await safeRpc(async () => {
        const featRes = await client.call<{
          features: HarnessFeatures;
          active_preset?: FeaturePreset;
        }>("features.get", { scope: "machine" });
        if (featRes?.features) {
          dispatch({
            type: "features.updated",
            features: featRes.features,
            activePreset: featRes.active_preset ?? null,
          });
        }
      });
      await safeRpc(async () => {
        const usageRes = await client.call<{
          quota_buckets?: QuotaBucketStatus[];
          cache_ttl_remaining_ms?: number | null;
          refreshing?: boolean;
        }>("usage.get", {session_id:state().activeSessionId??undefined});
        if (usageRes?.refreshing) setUsageRefreshPending(true);
        if (usageRes) {
          dispatch({
            type: "usage.updated",
            quotaBuckets: usageRes.quota_buckets,
            cacheTtlRemainingMs: usageRes.cache_ttl_remaining_ms ?? null,
            observedAtMs: Date.now(),
          });
        }
      });
    } catch (err) {
      dispatch({
        type: "notice.push",
        message: `连接失败 / Connect failed: ${err instanceof Error ? err.message : String(err)}`,
      });
    }
  }

  onMount(async () => {
    let usageBusy = false;
    let lastUsagePoll=0;
    const timer = setInterval(() => {
      setNowMs(Date.now());
      if (client.isConnected && (usageRefreshPending() || Date.now()-lastUsagePoll>15000) && !usageBusy) {
        usageBusy = true;lastUsagePoll=Date.now();
        // RPC 只读快照；后台刷新中才轮询，不制造并行探针 / Poll snapshots only while refreshing; never spawn parallel probes.
        void client.call<{ quota_buckets?: QuotaBucketStatus[]; cache_ttl_remaining_ms?:number|null; refreshing?: boolean }>("usage.get", {session_id:state().activeSessionId??undefined})
          .then((res) => {
            dispatch({ type: "usage.updated", quotaBuckets: res.quota_buckets, cacheTtlRemainingMs:res.cache_ttl_remaining_ms??null, observedAtMs: Date.now() });
            setUsageRefreshPending(!!res.refreshing);
          }).catch(() => setUsageRefreshPending(false)).finally(() => { usageBusy = false; });
      }
    }, 1000);
    onCleanup(() => {
      clearInterval(timer);
      client.disconnect();
    });

    const restoreCookie = async (): Promise<boolean> => {
      const version=authGeneration.current();
      let session = await fetchAuthSession();
      if (!session && !isLanEntry(window.location.hostname)) {
        const response = await fetch("/auth/local/browser", {method:"POST", credentials:"same-origin"});
        if (!response.ok) throw new Error("本机登录失败 / Local login failed");
        session = await fetchAuthSession();
      }
      if(!authGeneration.isCurrent(version))return !!authSession();
      setAuthSession(session);
      if (session && !client.isConnected) await connectAndBootstrap();
      return !!session;
    };
    const fragments = watchLoginFragments(window, pairWith, async () => {
      setPairError("链接已失效 / Link expired or already used");
      return restoreCookie();
    });
    const refreshAuth = async () => {
      try {
        const hadSession = !!authSession();const version=authGeneration.current();
        let session = await fetchAuthSession();
      if (!session && !isLanEntry(window.location.hostname)) {
        const response = await fetch("/auth/local/browser", {method:"POST", credentials:"same-origin"});
        if (!response.ok) throw new Error("本机登录失败 / Local login failed");
        session = await fetchAuthSession();
      }
        if(!authGeneration.isCurrent(version))return;
        setAuthSession(session);
        if (!session) client.disconnect();
        else if (!hadSession) await connectAndBootstrap();
      } catch { /* 离线保留重连机会 / Keep reconnect possible while offline. */ }
    };
    const authTimer = setInterval(() => void refreshAuth(), 12 * 60 * 60 * 1000);
    const visible = () => { if (document.visibilityState === "visible") void refreshAuth(); };
    document.addEventListener("visibilitychange", visible);
    onCleanup(() => {
      fragments.dispose(); clearInterval(authTimer);
      document.removeEventListener("visibilitychange", visible);
    });
    if (await fragments.initial) return;
    try {
      await restoreCookie();
    } catch { /* 尚未认证或离线 / Not authenticated yet or offline. */ }
  });

  let revertSignature = "";
  createEffect(() => {
    const s = activeSession();
    const users = s?.messages.filter(m=>m.role==="user") ?? [];
    const signature=(s?.session_id??"")+":"+users.map(m=>m.message_id).join(",");
    if(signature!==revertSignature){revertSignature=signature;setTargetCheckpointId(users.at(-1)?.message_id??"");}
  });

  const activeSession = createMemo(() => {
    const sid = state().activeSessionId;
    return sid ? state().sessions[sid] ?? null : null;
  });

  const partitionedSessions = createMemo(() => partitionSessions(state().sessions));
  const activeSessions = createMemo(() => partitionedSessions().active);
  const archivedSessions = createMemo(() => partitionedSessions().archived);
  const sessionList = createMemo(() =>
    sessionTab() === "archived" ? archivedSessions() : activeSessions(),
  );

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
  createEffect(()=>{const id=state().activeSessionId;if(id!==usageSessionId){usageSessionId=id;setUsageRefreshPending(true);dispatch({type:"usage.updated",cacheTtlRemainingMs:null,observedAtMs:Date.now()});}});
  const remainingCacheMs = createMemo(() => {
    const base = state().cacheTtlRemainingMs;
    const obs = state().cacheTtlObservedAtMs;
    if (base === null || obs === null) return null;
    return Math.max(0, base - (nowMs() - obs));
  });

  const quotaOrder = ["agy:gemini", "agy:argon", "claude:weekly"];

  /** 消费一次性凭据；片段入口已在调用前清除秘密。/ Consume one-shot credentials; fragment ingress clears secrets before calling. */
  const pairWith = async (raw: string, local = false): Promise<boolean> => {
    if(pairBusy())return false;
    const version=authGeneration.begin();
    setPairBusy(true);setActionFeedback("正在配对并连接 / Pairing and connecting…");
    setPairError("");
    const normalized = normalizePairCode(raw);
    const codeOrKey = normalized ?? raw.trim();
    if (!codeOrKey) {setPairError("请输入配对码 / Enter a pairing code");setPairBusy(false);return false;}
    try {
      const label = isLanEntry(window.location.hostname) ? "phone" : "web-client";
      await pairConsume(codeOrKey, label, "", local);
      client.disconnect();
      if (local) setView("devices");
      setPairCode("");
      if (window.location.hash.startsWith("#p=")) {
        window.history.replaceState(null, "", window.location.pathname);
      }
      const session = requireCookie(await fetchAuthSession());
      if(!authGeneration.isCurrent(version))return false;
      authGeneration.begin(); // 登录提交也推进代际，淘汰配对期间的旧探测 / Committing login invalidates probes started during pairing.
      setAuthSession(session);
      await connectAndBootstrap();
      if(!client.isConnected)throw new Error("已配对，但连接未就绪，请检查连接提示后重试 / Paired, but connection is not ready");
      setActionFeedback("配对成功，已连接 / Paired and connected");
      return true;
    } catch (err) {
      setPairError(err instanceof Error ? err.message : String(err));
      setActionFeedback("配对失败，请查看上方原因后重试 / Pairing failed; review the reason and retry");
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
    client.disconnect();
    setAuthSession(null);
  };

  const handleSendTurn = async (e: Event) => {
    e.preventDefault();
    const s = activeSession();
    if (!composerText().trim()) return;
    if(!s){await createDefaultSession();return;}
    const sid = s.session_id;
    if(!providerReady(currentTarget().provider_id) && !tierReady(s.baseline_tier)){setView("providers");return;}
    setActionFeedback("");
    setSendingSince(v=>({...v,[sid]:Date.now()}));
    const sent=await safeRpc(() =>
      sendComposerDraft(
        client,
        {
          session_id: sid,
          expected_seq: s?.lastSeq ?? "0",
          text: composerText(),
          delivery: delivery(),


        },
        () => setComposerText(""),
      ),
    );
    if(!sent.ok)setSendingSince(v=>{const n={...v};delete n[sid];return n;});
  };

  const handleStopRun = async () => {
    const s=activeSession();if(!s?.activeRunId){setActionFeedback("回合已结束，当前没有可停止的任务 / Run already finished");return;}
    if(stopping())return;setStopping(true);setActionFeedback("正在停止 / Stopping…");
    try{const res=await safeRpc(()=>client.mutate<{status:string}>("turn.interrupt",{session_id:s.session_id,run_id:s.activeRunId,reason:"user_stop"}));
    if(res.ok)setActionFeedback(res.value.status==="already_terminal"?"回合已在停止请求到达前结束 / Run finished before the stop request arrived":"已发送停止请求，正在收尾 / Stop requested; finalizing");}finally{setStopping(false);}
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

  // 按需逐块加载大正文，避免超出帧预算 / Load large bodies on demand in frame-bounded chunks.
  const loadMessageContent = async (sessionId: string, messageId: string) => safeRpc(async () => {
    let offset: number | null = 0;
    let text = "";
    while (offset !== null) {
      const chunk: { text: string; next_offset: number | null } = await client.call("message.content", { session_id: sessionId, message_id: messageId, offset });
      text += chunk.text; offset = chunk.next_offset;
    }
    dispatch({ type: "message.content.loaded", sessionId, messageId, text });
  });

  const canRestoreFiles=()=> (state().connection.device?.scopes ?? authSession()?.scopes ?? []).includes("exec");
  const handleRevert = async (mode: RevertMode) => {
    const s=activeSession();if(!s)return;
    if(mode!=="context_only"&&!canRestoreFiles()){dispatch({type:"notice.push",message:"FILE_REVERT_EXEC_REQUIRED"});return;}
    if(!targetCheckpointId()){setActionFeedback("没有可回退的内容");return;}
    await confirmedRevert(mode,"撤销所选轮及之后的回合 / Before selected turn",message=>window.confirm(message),async()=>{
      const res=await safeRpc(()=>client.mutate("session.revert",{session_id:s.session_id,expected_seq:s.lastSeq,before_message_id:targetCheckpointId()||undefined,mode}));
      if(res.ok)setActionFeedback("回退已完成 / Revert completed: "+mode+" · "+targetCheckpointId());
    });
  };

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

  const createDefaultSession = singleFlight(async () => {
    setCreating(true);
    setActionFeedback("正在新建会话…");
    try {
      const defaultTitle = `会话 ${Object.keys(state().sessions).length + 1}`;
      const res = await safeRpc(() =>
        client.mutate<{ session_id?: string }>("session.create", {
          workspace_id: "default",
          title: defaultTitle,
          baseline_tier: defaultBaselineTier(),
          inherit_auto_selection:true,
          policy_id: "default",
        }),
      );
      if (res.ok && res.value?.session_id) {
        const sid = res.value.session_id;
        setSessionTab("active");
        dispatch({ type: "session.select", sessionId: sid, title: defaultTitle });
        setView("chat");
        setShowSessionsMobile(false);
        await safeRpc(() => client.addSessions([sid]));
        dispatch({ type: "session.select", sessionId: sid, title: defaultTitle });
        await refreshSessionDirectory();
        setActionFeedback("已创建并进入新会话");
      } else {
        setActionFeedback("新建失败，请查看错误提示并重试");
      }
    } finally {
      setCreating(false);
    }
  });

  const openCreateModal = () => {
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
    });
    if (!built.ok) {
      setCreateError(built.error);
      return;
    }
    setCreating(true);
    setCreateError("");
    try {
      const created = await client.mutate<{ session_id?: string }>("session.create", {...built.params,inherit_auto_selection:true});
      if (created?.session_id) {
        const sid = created.session_id;
        const createdTitle = String(built.params.title ?? "");
        setCreateModalOpen(false);
        setSessionTab("active");
        dispatch({ type: "session.select", sessionId: sid, title: createdTitle });
        setView("chat");
        setShowSessionsMobile(false);
        await safeRpc(() => client.addSessions([sid]));
        dispatch({ type: "session.select", sessionId: sid, title: createdTitle });
        await refreshSessionDirectory();
        setActionFeedback("已创建并进入新会话");
      }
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
          if (!client.isSessionTracked(sess.session_id)) {
            await safeRpc(() => client.addSessions([sess.session_id]));
          }
          setSessionTab("active");
          dispatch({ type: "session.select", sessionId: sess.session_id });
        } else if (state().activeSessionId === sess.session_id) {
          const nextActive = activeSessions().find((s) => s.session_id !== sess.session_id);
          if (nextActive) {
            dispatch({ type: "session.select", sessionId: nextActive.session_id });
          }
        }
        setActionFeedback(archive ? "会话已归档" : "会话已取消归档");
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
        client.removeSessions([target.session_id]);
        dispatch({ type: "session.deleted", sessionId: target.session_id });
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
    if(override)return override;
    if(s?.explicit_model){const slash=s.explicit_model.indexOf("/");return {provider_id:s.explicit_model.slice(0,slash),model_id:s.explicit_model.slice(slash+1),default_thinking:s.thinking??"off"};}
    const binding=state().tiers.find(t=>t.tier===s?.baseline_tier)??state().tiers[0];
    if(binding?.fallback && !providerReady(binding.primary.provider_id) && providerReady(binding.fallback.provider_id))return binding.fallback;
    const target=binding?.primary ?? {provider_id:"",model_id:"",default_thinking:"off" as const};
    return {...target,default_thinking:s?.thinking??target.default_thinking};
  };
  const changeSession=async(patch:Record<string,unknown>,target?:TierBindingTarget)=>{
    const s=activeSession();if(!s||updatingSession())return;setUpdatingSession(true);
    try {const res=await safeRpc(()=>client.mutate<{seq:string}>("session.update",{session_id:s.session_id,expected_seq:sessionRevisions.next(s.session_id,s.lastSeq),patch}));
    if(res.ok){sessionRevisions.acknowledge(s.session_id,res.value.seq);setSessionChoices(prev=>{const next={...prev};if(target)next[s.session_id]=target;else delete next[s.session_id];return next;});setActionFeedback("会话模型设置已保存 / Session model selection saved");}}finally{setUpdatingSession(false);}
  };
  const waitingSince=()=>{const s=activeSession();if(!s)return null;const started=s.events.filter(e=>e.type==="run.started"&&e.run_id===s.activeRunId).at(-1);const optimistic=sendingSince()[s.session_id];const ended=s.events.filter(e=>e.type==="run.finished").at(-1)?.at_ms??0;return started?.at_ms??(optimistic && optimistic>ended?optimistic:null);};

  const isUnsupported = (method: string) =>
    isMethodUnsupported(
      state().connection.advertisedMethods,
      state().connection.unsupportedMethods,
      method,
    );

  return (
    <div class="app-shell">
      {/* Top Bar: Quota Pools + Cache Countdown + Connection + Settings */}
      <header class="topbar">
        <div class="topbar-brand">
          <strong>Harness</strong>
          <span class={`status-dot status-${state().connection.status}`}>
            {state().connection.status}
          </span>
          <Show when={state().connection.device}>
            {(dev) => <span class="muted hide-mobile">dev:{dev().id.slice(0, 8)}</span>}
          </Show>
        </div>

        <div class="quota-strip" aria-label="Quota Pools & Cache TTL">
          <For each={quotaOrder}>
            {(bucketId) => {
              const qb = () => state().quotaBuckets[bucketId];
              return (
                <div class="quota-chip">
                  <span class="quota-label">{qb()?.label ?? bucketId}</span>
                  <strong class="quota-val">{qb() ? formatQuotaPool(qb()!) : "暂不可用：尚未取得额度数据"}</strong>
                </div>
              );
            }}
          </For>
          <div class="quota-chip cache-chip">
            <span class="quota-label">Cache TTL</span>
            <strong class="quota-val">{formatCountdown(remainingCacheMs())}</strong>
          </div>
        </div>

        <div class="topbar-actions">
          <fieldset class="auth-controls" disabled={!ready()} title={!ready() ? "先配对 / Pair first (or reconnect)" : ""}>
          <button
            type="button"
            class="btn-secondary btn-sm show-mobile"
            onClick={() => setShowSessionsMobile((v) => !v)}
          >
            会话 / Sessions
          </button>
          <button
            type="button"
            class="btn-secondary btn-sm show-mobile"
            onClick={() => setShowPinMobile((v) => !v)}
          >
            📌 Pin
          </button>
          <Show when={canManage()}>
            <button
              type="button"
              class="btn-primary" title="手机扫码配对入口 / Phone pairing QR"
              onClick={() => setView((v) => (v === "devices" ? "chat" : "devices"))}
            >
              📱 显示手机配对二维码 / Phone pairing QR
            </button>
          </Show>
          <button type="button" class="btn-secondary btn-sm" onClick={()=>setView("providers")}>供应商 / 账户</button>
          <button
            type="button"
            class={view() === "settings" ? "btn-primary btn-sm" : "btn-secondary btn-sm"}
            onClick={() => setView((v) => (v === "settings" ? "chat" : "settings"))}
          >
            {view() === "settings" ? "返回对话 / Chat" : "设置 / Settings"}
          </button>
          </fieldset>
          <Show when={authSession()}>
            <button type="button" class="btn-secondary btn-sm" disabled={!ready()} title={!ready() ? "先配对 / Pair first (or reconnect)" : ""} onClick={handleLogout}>
              注销 / Logout
            </button>
          </Show>
        </div>
      </header>

      <Show when={buildMismatch()}><div class="notice-banner badge-warn" role="alert">{buildMismatch()}</div></Show>
      {/* Capability / Warning Notices */}
      <Show when={state().notices.length > 0}>
        <div class="notices-bar">
          <For each={state().notices}>
            {(msg, idx) => (
              <div class="notice-banner">
                <span>{explainError(msg)}<details><summary>原始信息 / Details</summary>{msg}</details></span>
                <button
                  type="button"
                  class="btn-link"
                  onClick={() => dispatch({ type: "notice.clear", index: idx() })}
                >
                  ×
                </button>
              </div>
            )}
          </For>
        </div>
      </Show>

      <Show when={actionFeedback()}><div class="notice-banner" role="status">{actionFeedback()}</div></Show>
      <Show when={pairError()}><div role="alert" class="pair-error">{pairError()}</div></Show>
      {/* Reconnect banner: the client auto-resumes from its cursor / 自动重连提示 */}
      <Show when={authSession() && state().connection.status !== "connected"}>
        <div class="reconnect-bar" role="status">
          {state().connection.status === "connecting"
            ? "正在连接 / Connecting..."
            : "连接已断开，自动重连并按 seq 续传 / Disconnected, auto-reconnecting from cursor"}
        </div>
      </Show>

      {/* Pair / Auth Banner when disconnected */}
      <Show when={isLanEntry(window.location.hostname) && !authSession() && state().connection.status !== "connected"}>
        <form class="pair-bar" onSubmit={handlePair}>
          <strong>电脑登录 / 手机配对 · Desktop login / Phone pairing</strong>

          <span>手机请扫电脑“手机配对”页上的二维码，配对一次即可。/ Scan the PC pairing QR once.</span>
          <Show when={pairError()}><span role="alert" class="pair-error">{pairError()}</span></Show>
          <input
            type="text"
            inputmode="text"
            autocapitalize="characters"
            autocomplete="one-time-code"
            spellcheck={false}
            placeholder={isLanEntry(window.location.hostname)?"手机配对码 XXXX-XXXX / Phone pairing code":"电脑主密钥或配对码 / Desktop key or pairing code"}
            value={pairCode()}
            onInput={(e) => setPairCode(e.currentTarget.value)}
          />
          <button type="submit" class="btn-primary btn-sm" disabled={pairBusy()}>
            配对连接 / Pair & Connect
          </button>
        </form>
      </Show>

      <Show when={!ready()}><div class="badge-warn" role="status">先配对；已配对请等待重新连接 / Pair first, or wait for reconnection</div></Show>
      <fieldset class="auth-controls" disabled={!ready()} title={!ready() ? "先配对 / Pair first (or reconnect)" : ""}>
      <Show
        when={view() === "chat"}
        fallback={
          <>
            <Show when={view() === "providers"}><Providers items={providers()} onClose={()=>setView("chat")} onCheck={async id=>{await client.call("provider.check",{provider_id:id});await refreshProviders();}} onSave={async provider=>{await client.call("provider.save",{provider});await refreshProviders();}}/></Show>
            <Show when={view() === "devices"}>
              <Devices
                connected={state().connection.status === "connected"}
                createPair={createPair}
                listDevices={listDevices}
                revokeDevice={revokeDevice}
                onNotice={(message) => dispatch({ type: "notice.push", message })}
              />
            </Show>
            <Show when={view() === "settings"}>
          <Settings
            providers={providers()}
            onRecheck={async id=>{await safeRpc(()=>client.call("provider.check",{provider_id:id}));await refreshProviders();}}
            onConfigure={()=>setView("providers")}
            tiers={state().tiers}
            availableModels={state().availableModels}
            features={state().features}
            activePreset={state().activePreset}
            advertisedMethods={state().connection.advertisedMethods}
            unsupportedMethods={state().connection.unsupportedMethods}
            loadDecision={async () => {const s=await client.call<DecisionSettings>("decision.get", {});setAutoConfig(s);return s;}}
            saveDecision={async (config, api_key) => {const s=await client.call<DecisionSettings>("decision.set", { config, api_key });setAutoConfig(s);return s;}}
            onSaveTier={async (scope,binding)=>{await client.mutate("tier.set",buildTierSetParams(scope,binding));dispatch({type:"tiers.updated",tiers:state().tiers.map(t=>t.tier===binding.tier?binding:t)});}}
            onApplyPreset={async (preset, nextFeatures) => {
              dispatch({ type: "features.updated", features: nextFeatures, activePreset: preset });
              await safeRpc(() =>
                client.mutate(
                  "features.set",
                  { scope: "machine", preset },
                  { dedupeKey: `features.set:preset:${preset}` },
                ),
              );
            }}
            onToggleFeature={async (patch, nextFeatures) => {
              dispatch({ type: "features.updated", features: nextFeatures });
              await safeRpc(() =>
                client.mutate("features.set", { scope: "machine", patch }),
              );
            }}
            onClose={() => setView("chat")}
          />
            </Show>
          </>
        }
      >
        <main class="workspace-grid">
          {/* Left: Sessions */}
          <aside class={showSessionsMobile() ? "sidebar open" : "sidebar"}>
            <div class="sidebar-header">
              <strong>会话</strong>
              <div class="row-gap">
                <button
                  type="button"
                  class="btn-secondary btn-sm show-mobile"
                  onClick={() => setShowSessionsMobile(false)}
                >
                  关闭
                </button>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={creating() || isUnsupported("session.create")}
                  title={isUnsupported("session.create") ? "CAPABILITY_UNSUPPORTED" : ""}
                  onClick={openCreateModal}
                >
                  {creating() ? "新建中…" : "+ 新建"}
                </button>
              </div>
            </div>
            <div class="session-tabs" role="tablist" aria-label="会话视图切换">
              <button
                type="button"
                role="tab"
                aria-selected={sessionTab() === "active"}
                class={sessionTab() === "active" ? "session-tab active" : "session-tab"}
                onClick={() => setSessionTab("active")}
              >
                全部会话 ({activeSessions().length})
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={sessionTab() === "archived"}
                class={sessionTab() === "archived" ? "session-tab active" : "session-tab"}
                onClick={() => setSessionTab("archived")}
              >
                已归档 ({archivedSessions().length})
              </button>
            </div>
            <Show when={isUnsupported("session.create")}>
              <div class="badge-warn">session.create 不可用</div>
            </Show>
            <div class="session-list">
              <For
                each={sessionList()}
                fallback={
                  <div class="muted pad-sm">
                    {sessionTab() === "archived" ? "暂无已归档会话" : "暂无会话"}
                  </div>
                }
              >
                {(sess) => (
                  <div
                    class={
                      sess.session_id === state().activeSessionId
                        ? "session-item active"
                        : "session-item"
                    }
                    data-session-id={sess.session_id}
                  >
                    <button
                      type="button"
                      class="session-main"
                      onClick={async () => {
                        if (!client.isSessionTracked(sess.session_id)) {
                          await safeRpc(() => client.addSessions([sess.session_id]));
                        }
                        dispatch({ type: "session.select", sessionId: sess.session_id });
                        setShowSessionsMobile(false);
                      }}
                    >
                      <div class="session-title">{sess.title || "会话 / Session"}</div>
                      <div class="muted small">
                        {sess.active_tier} · {sess.activeRunId ? "运行中" : "空闲"}
                        {sess.workspaceId && sess.workspaceId !== "default"
                          ? ` · 目录:${shortWorkspaceLabel(sess.workspacePath ?? sess.workspaceId)}`
                          : ""}
                        {sess.lastActivityAtMs ? ` · ${new Date(sess.lastActivityAtMs).toLocaleString("zh-CN")}` : ""}
                      </div>
                    </button>
                    <div class="session-actions">
                      <button
                        type="button"
                        class="btn-secondary btn-xs"
                        disabled={archivingId() === sess.session_id}
                        onClick={(e) => {
                          e.stopPropagation();
                          void handleArchiveToggle(sess, !sess.archived);
                        }}
                      >
                        {sess.archived ? "取消归档" : "归档"}
                      </button>
                      <Show when={canManage()}>
                        <button
                          type="button"
                          class="btn-danger btn-xs"
                          disabled={deletingSession()}
                          onClick={(e) => {
                            e.stopPropagation();
                            requestDeleteSession(sess);
                          }}
                        >
                          删除
                        </button>
                      </Show>
                    </div>
                  </div>
                )}
              </For>
            </div>
          </aside>

          {/* Center: Timeline + Live Blocks + Three-Way Revert + Composer */}
          <section class="chat-pane">
            <div class="chat-toolbar">
              <div>
                <strong>{activeSession() ? (activeSession()?.title || "会话 / Session") : "未选择会话 / No Session"}</strong>
                <Show when={activeSession()}><div class="row-gap">
                  <select aria-label="会话档位 / Session tier" disabled={updatingSession() || !!activeSession()?.activeRunId} value={autoConfig()?.auto_tier&&autoConfig()?.auto_tier_mode==="tier"&&selection().tier_auto?"auto":activeSession()?.baseline_tier} onChange={e=>void (e.currentTarget.value==="auto"?changeSession({auto_tier_selection:{...selection(),tier_auto:true}}):changeSession({baseline_tier:e.currentTarget.value}))}>
                    <Show when={autoConfig()?.auto_tier&&autoConfig()?.auto_tier_mode==="tier"}><option value="auto">自动（基准 {selection().baseline_tier}）</option></Show>
                    <For each={state().tiers}>{t=><option value={t.tier} disabled={!tierReady(t.tier)}>{t.tier}{tierReady(t.tier)?"":" · 未配置 / Not configured"}</option>}</For>
                  </select>
                  <ModelChoice target={currentTarget()} providers={providers()} autoThinkingEnabled={!!autoConfig()?.auto_tier&&(autoConfig()?.auto_tier_mode??"effort")==="effort"} autoThinking={selection().effort_auto} thinkingBaseline={selection().baseline_effort} onAutoThinking={()=>void changeSession({auto_tier_selection:{...selection(),effort_auto:true}})} onRecheck={async id=>{await safeRpc(()=>client.call("provider.check",{provider_id:id}));await refreshProviders();}} disabled={updatingSession() || !!activeSession()?.activeRunId} onConfigure={()=>setView("providers")} onChange={t=>void changeSession({explicit_model:t.provider_id+"/"+t.model_id,thinking:t.default_thinking},t)}/>
                  <label>权限模式 / Permissions <select aria-label="权限模式 / Permissions" disabled={updatingSession()} value={activeSession()?.policyId??"default"} onChange={e=>void changeSession({policy_id:e.currentTarget.value})}>
                    <option value="default">每次询问 / Ask every time</option><option value="auto_edits">自动允许编辑 / Allow edits</option><option value="auto_approve">全部允许 / Allow all</option>
                  </select></label>
                  <Show when={autoConfig()?.auto_tier&&(selection().effort_auto||selection().tier_auto)}><label>自动回退基准<select aria-label="自动回退基准" value={autoConfig()?.auto_tier_mode==="tier"?selection().baseline_tier:selection().baseline_effort} onChange={e=>{const s=selection();void changeSession({auto_tier_selection:{...s,...(autoConfig()?.auto_tier_mode==="tier"?{baseline_tier:e.currentTarget.value}:{baseline_effort:e.currentTarget.value})}});}}><For each={autoConfig()?.auto_tier_mode==="tier"?["low","med","high"]:["off","low","medium","high","xhigh"]}>{v=><option value={v}>{v}</option>}</For></select></label></Show>
                  <span class="muted small">{activeSession()?.baseline_tier} · {currentTarget().provider_id} · {currentTarget().model_id} · 思考 {currentTarget().default_thinking} · 工作区 {activeSession()?.workspacePath ?? activeSession()?.workspaceId ?? "default"}</span>
                </div></Show>
              </div>

              <Show when={!canRestoreFiles()}><span class="badge-warn">当前配对设备无文件恢复权限；仅上下文可用。文件恢复需电脑本机管理员登录 / File restore requires local administrator login</span></Show>
              {/* Three-way independent revert buttons */}
              <div class="revert-bar" aria-label="Three-way Revert / 三向独立回退">
                <span class="muted small">回退 / Revert:</span>
                 <select aria-label="回退目标 / Revert target" value={targetCheckpointId()} onChange={e=>setTargetCheckpointId(e.currentTarget.value)} disabled={!!activeSession()?.activeRunId || !targetCheckpointId()}>
                   <For each={activeSession()?.messages.filter(m=>m.role==="user")??[]}>{(m,i)=><option value={m.message_id}>第 {i()+1} 轮之前 · {m.text.slice(0,22)}</option>}</For>
                 </select>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={!activeSession() || !targetCheckpointId() || !!activeSession()?.activeRunId || isUnsupported("session.revert")}
                  onClick={() => handleRevert("context_only")}
                >
                  仅上下文 / Context Only
                </button>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={!activeSession() || !targetCheckpointId() || !!activeSession()?.activeRunId || isUnsupported("session.revert")}
                  onClick={() => handleRevert("files_only")}
                >
                  仅文件 / Files Only
                </button>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={!activeSession() || !targetCheckpointId() || !!activeSession()?.activeRunId || isUnsupported("session.revert")}
                  onClick={() => handleRevert("both")}
                >
                  双回退 / Both
                </button>
                <Show when={isUnsupported("session.revert")}>
                  <span class="badge-warn">不可用 / Unavailable</span>
                </Show>
              </div>
            </div>

            <div class="messages-scroll" ref={timelineContainer}><div class="timeline-content" ref={attachTimeline}>
              <Show when={ready() && !state().tiers.some(t=>tierReady(t.tier))}><div class="empty-state">未配置可用供应商 / No available provider<button type="button" onClick={()=>setView("providers")}>去配置供应商 / Configure providers</button></div></Show>
              <Show when={waitingSince()}>{since=><div role="status">正在思考{(()=>{const p=liveBlockList().length>0?null:runPhaseLabel(activeSession()?.events??[],activeSession()?.activeRunId??null);return p?` · ${p}`:"";})()} · 已等待 {Math.max(0,Math.floor((nowMs()-since())/1000))} 秒 / Thinking</div>}</Show>
              <For each={backendNotices(activeSession()?.events ?? [])}>{(message) =>
                <div class="notice-banner" role="alert">{explainError(message)}<details><summary>原始信息 / Details</summary>{message}</details></div>
              }</For>
              <Show
                when={
                  (activeSession()?.messages.length ?? 0) > 0 || liveBlockList().length > 0
                }
                fallback={
                  <div class="empty-state muted">
                    等待会话事件或发送消息 / Waiting for events or send a message...
                  </div>
                }
              >
                <For each={activeSession()?.messages ?? []}>
                  {(msg) => (<>
                    <article class={`msg-card role-${msg.role} ${msg.status === "failed" || msg.status === "uncertain" ? "turn-failed" : ""}`}>
                      <Show when={msg.status === "failed" || msg.status === "uncertain"}><div role="alert">发送失败 / Failed: {explainError(msg.failureReason ?? "")}<details><summary>原因 / Reason</summary>{msg.failureReason}</details></div></Show>
                      <Show when={msg.status === "partial"}><div role="alert">已收到回复，但后续步骤失败 / Reply received; a later step failed: {explainError(msg.failureReason ?? "")}</div></Show>
                      <Show when={msg.status === "interrupted" || msg.status === "cancelled"}><div>已中断 / Interrupted</div></Show>
                      <div class="msg-meta">
                        <strong>{msg.role}</strong>

                        <button
                          type="button"
                          class="btn-link small"
                          disabled={isUnsupported("pin.toggle")}
                          onClick={() => handleTogglePin("message", msg.message_id, true)}
                        >
                          📌 Pin
                        </button>
                      </div>
                      <Thinking reasoning={msg.reasoning} tokens={msg.rawThinkingTokens} backend={msg.backend} model={msg.actualModel} />
                      <Show when={msg.actualModel}><span class="muted small">实际模型：{msg.actualModel}</span></Show>
                      <Show when={modelMismatch(msg.selectedModel,msg.actualModel)}><strong role="alert" class="badge-warn">所选模型与实际模型不一致：{msg.selectedModel} → {msg.actualModel}</strong></Show>
                      <div class="msg-body"><Markdown text={msg.text}/></div>
                      <Show when={msg.contentDeferred}>
                        <button type="button" class="btn-link small" onClick={() => void loadMessageContent(msg.session_id, msg.message_id)}>
                          加载完整正文 / Load full text
                        </button>
                      </Show>
                    </article>
                    <Show when={msg.role==="user"}><ToolActivity events={toolEventsForMessage(activeSession()?.events??[],msg.message_id)} onSkipPrefetch={call_id=>client.mutate("prefetch.skip",{session_id:msg.session_id,call_id})}/></Show>
                  </>)}
                </For>

                <For each={liveBlockList()}>
                  {(block) => (
                    <article class="msg-card live-block">
                      <div class="msg-meta">
                        <strong>{block.role ?? "assistant"}</strong>
                        <span class="badge-live">LIVE rev {block.rev}</span>
                      </div>
                      <Show when={block.reasoning}><Thinking reasoning={block.reasoning} live /></Show>
                      <div class="msg-body"><Markdown text={block.text}/></div>
                    </article>
                  )}
                </For>
              </Show>
            </div></div>

            {/* Composer */}
            <form class="composer" onSubmit={handleSendTurn}>
              <select
                value={delivery()}
                onChange={(e) => setDelivery(e.currentTarget.value as "queue" | "steer")}
                aria-label="Delivery mode"
              >
                <option value="queue">queue (排队)</option>
                <option value="steer">steer (插话)</option>
              </select>
              <input
                type="text"
                placeholder="输入指令 / Type message..."
                value={composerText()}
                onInput={(e) => setComposerText(e.currentTarget.value)}
                onFocus={() => warmDecision()}
              />

              <button
                type="submit"
                class="btn-primary"
                disabled={isUnsupported("turn.send")}
              >
                发送 / Send
              </button>
            </form>
          </section>

          {/* Right: Live Ledger Pin Panel */}
          <aside class={showPinMobile() ? "pin-panel open" : "pin-panel"}>
            <div class="sidebar-header">
              <strong>📌 活体账本 / Live Ledger</strong>
              <button
                type="button"
                class="btn-secondary btn-sm show-mobile"
                onClick={() => setShowPinMobile(false)}
              >
                关闭 / Close
              </button>
            </div>
            <div class="pin-list">
              <button type="button" class="btn-secondary btn-sm" disabled={!activeSession()} onClick={() => void safeRpc(async () => {
                const sessionId = activeSession()!.session_id;
                const result = await client.call<{ tower_summary: unknown; view_revision: string }>("session.get", { session_id: sessionId, include: "tower" });
                setTower({ sessionId, revision: result.view_revision, text: JSON.stringify(result.tower_summary, null, 2) });
              })}>记忆塔 / Memory tower ↻</button>
              <Show when={tower()?.sessionId === activeSession()?.session_id && tower()}>{(value) =>
                <details open><summary>只读快照 / Read-only snapshot #{value().revision}</summary><pre style={{ "white-space": "pre-wrap", "overflow-wrap": "anywhere" }}>{value().text}</pre></details>
              }</Show>
              <div class="muted small pad-sm">
                已钉住 / Pinned ({activeSession()?.pinnedItems.length ?? 0})
              </div>
              <For each={activeSession()?.pinnedItems ?? []}>
                {(item) => (
                  <div class="pin-item">
                    <span>
                      📌 [{item.target_kind}] {item.target_id}
                    </span>
                    <button
                      type="button"
                      class="btn-link small"
                      disabled={isUnsupported("pin.toggle")}
                      onClick={() => handleTogglePin(item.target_kind, item.target_id, false)}
                    >
                      取消 / Unpin
                    </button>
                  </div>
                )}
              </For>

              <div class="muted small pad-sm">
                账本笔记 / Notes ({activeSession()?.ledgerNotes.length ?? 0})
              </div>
              <For
                each={activeSession()?.ledgerNotes ?? []}
                fallback={<div class="muted small pad-sm">暂无笔记 / No notes</div>}
              >
                {(note) => (
                  <div class="note-item">
                    <div class="row-between">
                      <span class="muted small">
                        {note.kind} {note.status ? `· ${note.status}` : ""} {note.evidence_status ? "· 证据未验证 / Evidence unverified" : ""}
                      </span>
                      <button
                        type="button"
                        class="btn-link small"
                        disabled={isUnsupported("pin.toggle")}
                        onClick={() => handleTogglePin("note", note.note_id, !note.is_pinned)}
                      >
                        {note.is_pinned ? "📌 已钉" : "Pin"}
                      </button>
                    </div>
                    <div>{note.content}</div>
                  </div>
                )}
              </For>
            </div>
          </aside>
        </main>
      </Show>

      {/* Narrow-screen & desktop persistent Stop / Approve bar */}
      <footer class="sticky-action-bar" aria-label="Quick Stop and Approve / 快捷停止与批准">
        <button
          type="button"
          class="btn-danger"
          disabled={stopping() || !activeSession()?.activeRunId || isUnsupported("turn.interrupt")}
          onClick={handleStopRun}
        >
          {stopping()?"正在停止 / Stopping…":"⏹ 停止 / Stop"}
          <Show when={isUnsupported("turn.interrupt")}> (不可用)</Show>
        </button>

        <Show when={activeSession() && !activeSession()?.activeRunId}><span class="muted small">当前没有运行中的回合 / No active run</span></Show>
        <Show
          when={(activeSession()?.pendingPermissions.length ?? 0) > 0}
          fallback={
            <span class="muted small">无待批准权限 / No pending approvals</span>
          }
        >
          <For each={activeSession()?.pendingPermissions ?? []}>
            {(perm) => (
              <div class="approval-group">
                <span class="small">
                  批准 / Approve: <strong>{perm.action}</strong> · {perm.resources.join(", ")}
                  <span class="muted small">请求 / Request: {perm.permission_id.slice(-8)}</span>
                  <Show when={perm.preview}><pre>{perm.preview}</pre></Show>
                </span>
                <button
                  type="button"
                  class="btn-primary btn-sm"
                  disabled={
                    isUnsupported("permission.reply") ||
                    Boolean(submittingPermissions()[perm.permission_id])
                  }
                  onClick={() => handlePermissionReply(perm.permission_id, "once")}
                >
                  允许一次 / Once
                </button>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={
                    isUnsupported("permission.reply") ||
                    Boolean(submittingPermissions()[perm.permission_id])
                  }
                  onClick={() => handlePermissionReply(perm.permission_id, "always")}
                >
                  总是 / Always
                </button>
                <button
                  type="button"
                  class="btn-danger btn-sm"
                  disabled={
                    isUnsupported("permission.reply") ||
                    Boolean(submittingPermissions()[perm.permission_id])
                  }
                  onClick={() => handlePermissionReply(perm.permission_id, "reject")}
                >
                  拒绝 / Reject
                </button>
              </div>
            )}
          </For>
        </Show>
      </footer>
      </fieldset>
      <Show when={createModalOpen()}>
        <div
          class="modal-backdrop"
          role="presentation"
          onClick={() => {
            if (!creating()) setCreateModalOpen(false);
          }}
        >
          <form
            class="modal-card"
            role="dialog"
            aria-modal="true"
            aria-labelledby="create-session-title"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleConfirmCreateSession(e)}
          >
            <h3 id="create-session-title">新建会话</h3>
            <label class="modal-field">
              <span class="small">会话标题（可选）</span>
              <input
                type="text"
                placeholder="留空将使用默认标题"
                value={createTitle()}
                onInput={(e) => setCreateTitle(e.currentTarget.value)}
              />
            </label>
            <div class="modal-field">
              <span class="small">工作目录</span>
              <div class="ws-mode-tabs" role="radiogroup" aria-label="工作目录选择方式">
                <button
                  type="button"
                  role="radio"
                  aria-checked={createWsMode() === "existing"}
                  class={createWsMode() === "existing" ? "session-tab active" : "session-tab"}
                  onClick={() => {
                    setCreateWsMode("existing");
                    setCreateError("");
                  }}
                >
                  已有工作区
                </button>
                <button
                  type="button"
                  role="radio"
                  aria-checked={createWsMode() === "custom"}
                  class={createWsMode() === "custom" ? "session-tab active" : "session-tab"}
                  onClick={() => {
                    setCreateWsMode("custom");
                    setCreateError("");
                  }}
                >
                  手动输入路径
                </button>
              </div>
              <Show
                when={createWsMode() === "existing"}
                fallback={
                  <div class="modal-field">
                    <input
                      type="text"
                      aria-label="手动输入工作目录路径"
                      placeholder="例如 D:\Projects\my-repo"
                      value={createWsCustom()}
                      onInput={(e) => setCreateWsCustom(e.currentTarget.value)}
                    />
                    <span class="muted small">提交后由服务端校验该目录是否存在</span>
                  </div>
                }
              >
                <select
                  aria-label="选择已有工作区"
                  value={createWsSelected()}
                  onChange={(e) => setCreateWsSelected(e.currentTarget.value)}
                >
                  <For each={state().workspaces}>
                    {(ws) => (
                      <option value={ws.workspace_id}>
                        {workspaceOptionLabel(ws)}
                      </option>
                    )}
                  </For>
                </select>
              </Show>
            </div>
            <Show when={createError()}>
              <div class="badge-warn" role="alert">
                {createError()}
              </div>
            </Show>
            <div class="modal-actions">
              <button
                type="button"
                class="btn-secondary"
                disabled={creating()}
                onClick={() => setCreateModalOpen(false)}
              >
                取消
              </button>
              <button type="submit" class="btn-primary" disabled={creating()}>
                {creating() ? "创建中…" : "确认创建"}
              </button>
            </div>
          </form>
        </div>
      </Show>
      <Show when={deleteTarget()}>
        {(target) => (
          <div
            class="modal-backdrop"
            role="presentation"
            onClick={() => {
              if (!deletingSession()) setDeleteTarget(null);
            }}
          >
            <div
              class="modal-card"
              role="dialog"
              aria-modal="true"
              aria-labelledby="delete-session-title"
              onClick={(e) => e.stopPropagation()}
            >
              <h3 id="delete-session-title">确认删除会话</h3>
              <p>确定要永久删除会话「<strong>{target().title || "会话 / Session"}</strong>」吗？</p>
              <p class="muted small">
                删除后将彻底清除该会话的事件、消息、检查点、账本、工作集及不再被引用的文件快照，且无法恢复。
              </p>
              <div class="modal-actions">
                <button
                  type="button"
                  class="btn-secondary"
                  disabled={deletingSession()}
                  onClick={() => setDeleteTarget(null)}
                >
                  取消
                </button>
                <button
                  type="button"
                  class="btn-danger"
                  disabled={deletingSession()}
                  onClick={() => void confirmDeleteSession()}
                >
                  {deletingSession() ? "删除中…" : "确认删除"}
                </button>
              </div>
            </div>
          </div>
        )}
      </Show>
    </div>
  );
}

export default App;
