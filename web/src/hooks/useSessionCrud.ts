import { createEffect, createMemo, createSignal } from "solid-js";
import type { SafeRpc } from "../appRpc.ts";
import type { ComposerDrafts } from "../composerDraftCore.ts";
import type { FirstSession } from "../firstSessionCore.ts";
import {
  isChoiceOverrideActive,
  permissionReplyFeedback,
  type SessionChoiceOverride,
  type SessionRevisions,
} from "../interactionCore.ts";
import { explainError } from "../providerCore.ts";
import { type HarnessRpcClient, RpcError, RpcUnconfirmedError } from "../rpc.tsx";
import { buildCreateSessionParams, type StateAction } from "../state.tsx";
import type { AppState, PermissionDecision, PermissionRule, SessionView, Tier, TierBindingTarget } from "../types.ts";
import { randomUuid } from "../uuid.ts";
import { forkSessionRpc, supportsRpcMethod } from "../workbenchRpc.ts";

export function useSessionCrud(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  canManage: () => boolean;
  activeSession: () => SessionView | null;
  activeSessions: () => SessionView[];
  draftSession: () => string | undefined;
  composerDrafts: ComposerDrafts;
  firstSession: FirstSession;
  sessionRevisions: SessionRevisions;
  tierReady: (tier: Tier) => boolean;
  providerReady: (id: string) => boolean;
  providerUnavailable: (id: string) => boolean;
  refreshSessionDirectory: () => Promise<boolean>;
  purgeSessionCaches: (sid: string) => void;
  setSessionFilter: (f: "active" | "archived" | "all") => void;
  leaveSettings: () => boolean;
  setSheet: (sheet: null | "sessions" | "controls" | "quota") => void;
  setUsageRefreshPending: (pending: boolean) => void;
  setActionFeedback: (msg: string) => void;
}) {
  const [creating, setCreating] = createSignal(false);
  const [createModalOpen, setCreateModalOpen] = createSignal(false);
  const [createUltra, setCreateUltra] = createSignal(false);
  const [createTitle, setCreateTitle] = createSignal("");
  const [createWsMode, setCreateWsMode] = createSignal<"existing" | "custom">("existing");
  const [createWsSelected, setCreateWsSelected] = createSignal("default");
  const [createWsCustom, setCreateWsCustom] = createSignal("");
  const [createError, setCreateError] = createSignal("");
  const [homeWorkspacePick, setHomeWorkspacePick] = createSignal("");
  const [archivingId, setArchivingId] = createSignal<string | null>(null);
  const [deleteTarget, setDeleteTarget] = createSignal<{ session_id: string; title: string; lastSeq: string } | null>(
    null,
  );
  const [deletingSession, setDeletingSession] = createSignal(false);
  const [renameTarget, setRenameTarget] = createSignal<{ session_id: string; title: string; lastSeq: string } | null>(
    null,
  );
  const [renameText, setRenameText] = createSignal("");
  const [renaming, setRenaming] = createSignal(false);
  const [updatingSession, setUpdatingSession] = createSignal(false);
  const [forking, setForking] = createSignal(false);
  const [submittingPermissions, setSubmittingPermissions] = createSignal<Record<string, boolean>>({});
  const [sessionChoices, setSessionChoices] = createSignal<Record<string, SessionChoiceOverride>>({});

  const defaultBaselineTier = (): Tier =>
    opts.state().tiers.find((t) => t.tier === "med" && opts.tierReady(t.tier))?.tier ??
    opts.state().tiers.find((t) => opts.tierReady(t.tier))?.tier ??
    "low";

  const homeWorkspace = () => {
    const known = opts.state().workspaces;
    const has = (id: string) => known.some((w) => w.workspace_id === id);
    return has(homeWorkspacePick())
      ? homeWorkspacePick()
      : has("default")
        ? "default"
        : (known[0]?.workspace_id ?? "default");
  };

  const currentTarget = (): TierBindingTarget => {
    const s = opts.activeSession();
    const override = sessionChoices()[s?.session_id ?? ""];
    if (isChoiceOverrideActive(override, s?.lastSeq)) return override.target;
    if (s?.explicit_model) {
      const slash = s.explicit_model.indexOf("/");
      return {
        provider_id: s.explicit_model.slice(0, slash),
        model_id: s.explicit_model.slice(slash + 1),
        default_thinking: s.thinking ?? "off",
      };
    }
    const binding =
      opts.state().tiers.find((t) => t.tier === (s?.baseline_tier ?? defaultBaselineTier())) ?? opts.state().tiers[0];
    if (
      binding?.fallback &&
      opts.providerUnavailable(binding.primary.provider_id) &&
      opts.providerReady(binding.fallback.provider_id)
    ) {
      return { ...binding.fallback, default_thinking: s?.thinking ?? binding.fallback.default_thinking };
    }
    const target = binding?.primary ?? { provider_id: "", model_id: "", default_thinking: "off" as const };
    return { ...target, default_thinking: s?.thinking ?? target.default_thinking };
  };

  createEffect(() => {
    const s = opts.activeSession();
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

  const createDefaultSession = async (deviceId: string) => {
    setCreating(true);
    opts.setActionFeedback("正在新建会话…");
    try {
      return await opts.firstSession.create(opts.client, deviceId, {
        workspace_id: homeWorkspace(),
        title: `会话 ${Object.keys(opts.state().sessions).length + 1}`,
        baseline_tier: defaultBaselineTier(),
        inherit_auto_selection: true,
        policy_id: "default",
      });
    } catch (err) {
      opts.setActionFeedback(
        err instanceof RpcUnconfirmedError
          ? "新建会话未确认，消息未发出；连接恢复后点发送可确认原请求。"
          : "新建失败：" + explainError(err instanceof Error ? err.message : String(err)),
      );
    } finally {
      setCreating(false);
    }
  };

  // 回执丢失时留着原请求，再点一次用同一个命令号确认，不会多建一个 / A lost receipt keeps its request: the next click confirms the same session.
  let pendingCreate: { form: string; params: Record<string, unknown>; commandId: string } | undefined;

  const openCreateModal = () => {
    pendingCreate = undefined;
    setCreateUltra(false);
    setCreateTitle("");
    setCreateError("");
    const currentWs = opts.activeSession()?.workspaceId;
    const known = opts.state().workspaces;
    const validKnown = known.filter((w) => w.exists !== false);
    setCreateWsMode("existing");
    setCreateWsSelected(
      currentWs && validKnown.some((w) => w.workspace_id === currentWs)
        ? currentWs
        : (validKnown[0]?.workspace_id ?? known[0]?.workspace_id ?? "default"),
    );
    setCreateWsCustom("");
    setCreateModalOpen(true);
    void opts.refreshSessionDirectory();
  };

  const handleConfirmCreateSession = async (e: Event) => {
    e.preventDefault();
    if (creating()) return;
    const built = buildCreateSessionParams({
      mode: createWsMode(),
      selectedWorkspaceId: createWsSelected(),
      customWorkspacePath: createWsCustom(),
      title: createTitle(),
      defaultTitle: `会话 ${Object.keys(opts.state().sessions).length + 1}`,
      baselineTier: defaultBaselineTier(),
      ultra: createUltra(),
    });
    if (!built.ok) {
      setCreateError(built.error);
      return;
    }
    const form = JSON.stringify([createWsMode(), createWsSelected(), createWsCustom(), createTitle(), createUltra()]);
    const attempt =
      pendingCreate?.form === form
        ? pendingCreate
        : { form, params: { ...built.params, inherit_auto_selection: true }, commandId: randomUuid() };
    pendingCreate = attempt;
    setCreating(true);
    setCreateError("");
    try {
      const created = await opts.client.mutate<{ session_id?: string }>("session.create", attempt.params, {
        commandId: attempt.commandId,
      });
      const sid = created?.session_id;
      if (typeof sid !== "string" || !sid.trim()) {
        setCreateError("服务端未确认创建会话，请刷新会话列表后重试");
        return;
      }
      pendingCreate = undefined;
      const createdTitle = String(attempt.params.title ?? "");
      if (!opts.draftSession()) opts.composerDrafts.moveUnassigned(sid);
      setCreateModalOpen(false);
      opts.setSessionFilter("active");
      opts.dispatch({ type: "session.select", sessionId: sid, title: createdTitle });
      opts.leaveSettings();
      opts.setSheet(null);
      await opts.refreshSessionDirectory();
      opts.setActionFeedback("已创建并进入新会话");
    } catch (err) {
      if (err instanceof RpcError) pendingCreate = undefined;
      const raw =
        err instanceof RpcError ? `${err.method}: ${err.message}` : err instanceof Error ? err.message : String(err);
      setCreateError(explainError(raw));
    } finally {
      setCreating(false);
    }
  };

  const handleArchiveToggle = async (sess: SessionView, archive: boolean) => {
    if (archivingId()) return;
    if (archive && sess.activeRunId) {
      opts.setActionFeedback("该会话正在运行回合，请先停止后再归档");
      return;
    }
    setArchivingId(sess.session_id);
    try {
      const res = await opts.safeRpc(() =>
        opts.client.mutate<{ seq?: string }>("session.update", {
          session_id: sess.session_id,
          expected_seq: opts.sessionRevisions.next(sess.session_id, sess.lastSeq),
          patch: { archived: archive },
        }),
      );
      if (res.ok) {
        if (res.value?.seq) opts.sessionRevisions.acknowledge(sess.session_id, res.value.seq);
        if (!archive) {
          opts.setSessionFilter("active");
          opts.dispatch({ type: "session.select", sessionId: sess.session_id });
        } else if (opts.state().activeSessionId === sess.session_id) {
          const nextActive = opts.activeSessions().find((s) => s.session_id !== sess.session_id);
          if (nextActive) opts.dispatch({ type: "session.select", sessionId: nextActive.session_id });
        }
        void opts.refreshSessionDirectory();
        opts.setActionFeedback(archive ? "会话已归档，可在“已归档”筛选里找到" : "会话已取消归档");
      }
    } finally {
      setArchivingId(null);
    }
  };

  const requestDeleteSession = (sess: SessionView) => {
    if (sess.activeRunId) {
      opts.setActionFeedback("该会话正在运行回合，请先停止后再删除");
      return;
    }
    if (!opts.canManage()) {
      opts.setActionFeedback("当前设备缺少管理（manage）权限，无法删除会话");
      return;
    }
    setDeleteTarget({ session_id: sess.session_id, title: sess.title, lastSeq: sess.lastSeq });
  };

  const confirmDeleteSession = async () => {
    const target = deleteTarget();
    if (!target || deletingSession()) return;
    setDeletingSession(true);
    try {
      const res = await opts.safeRpc(() =>
        opts.client.mutate<{ deleted?: boolean; seq?: string }>("session.delete", {
          session_id: target.session_id,
          expected_seq: opts.sessionRevisions.next(target.session_id, target.lastSeq),
        }),
      );
      if (res.ok) {
        opts.composerDrafts.forget(target.session_id);
        opts.purgeSessionCaches(target.session_id);
        opts.dispatch({ type: "session.deleted", sessionId: target.session_id });
        if (!opts.state().activeSessionId && opts.client.isConnected) {
          void opts.safeRpc(() => opts.client.setTimelineSession(null));
        }
        setDeleteTarget(null);
        opts.setActionFeedback("会话已永久删除");
      } else {
        setDeleteTarget(null);
      }
    } finally {
      setDeletingSession(false);
    }
  };

  const requestRename = (sess: SessionView) => {
    setRenameTarget({ session_id: sess.session_id, title: sess.title, lastSeq: sess.lastSeq });
    setRenameText(sess.title);
  };

  const confirmRename = async (e: Event) => {
    e.preventDefault();
    const target = renameTarget();
    const title = renameText().trim();
    if (!target || renaming() || !title) return;
    if (title === target.title) {
      setRenameTarget(null);
      return;
    }
    setRenaming(true);
    try {
      const res = await opts.safeRpc(() =>
        opts.client.mutate<{ seq?: string }>("session.update", {
          session_id: target.session_id,
          expected_seq: opts.sessionRevisions.next(target.session_id, target.lastSeq),
          patch: { title },
        }),
      );
      if (res.ok) {
        if (res.value?.seq) opts.sessionRevisions.acknowledge(target.session_id, res.value.seq);
        setRenameTarget(null);
        opts.setActionFeedback("会话已重命名");
        void opts.refreshSessionDirectory();
      }
    } finally {
      setRenaming(false);
    }
  };

  const changeSession = async (patch: Record<string, unknown>, target?: TierBindingTarget) => {
    const s = opts.activeSession();
    if (!s || updatingSession()) return;
    setUpdatingSession(true);
    try {
      const res = await opts.safeRpc(() =>
        opts.client.mutate<{ seq: string }>("session.update", {
          session_id: s.session_id,
          expected_seq: opts.sessionRevisions.next(s.session_id, s.lastSeq),
          patch,
        }),
      );
      if (res.ok) {
        opts.sessionRevisions.acknowledge(s.session_id, res.value.seq);
        if (!Object.hasOwn(patch, "ultra")) {
          setSessionChoices((prev) => {
            const next = { ...prev };
            if (target) next[s.session_id] = { target, seq: res.value.seq };
            else delete next[s.session_id];
            return next;
          });
        }
        opts.setUsageRefreshPending(true);
        opts.setActionFeedback("会话设置已更新");
      }
    } finally {
      setUpdatingSession(false);
    }
  };

  const handleTogglePin = async (targetKind: "message" | "file_slice" | "note", targetId: string, pinned: boolean) => {
    const s = opts.activeSession();
    if (!s) return;
    await opts.safeRpc(() =>
      opts.client.mutate("pin.toggle", {
        session_id: s.session_id,
        target_kind: targetKind,
        target_id: targetId,
        pinned,
      }),
    );
  };

  const handlePermissionReply = async (permissionId: string, decision: PermissionDecision, rule?: PermissionRule) => {
    let expired = false;
    setSubmittingPermissions((prev) => ({ ...prev, [permissionId]: true }));
    try {
      const reply = await opts.safeRpc(() =>
        opts.client
          .mutate(
            "permission.reply",
            { permission_id: permissionId, decision, ...(rule ? { rule } : {}) },
            { dedupeKey: `permission.reply:${permissionId}` },
          )
          .catch((err) => {
            if (err instanceof RpcError && err.codeName === "NOT_FOUND") {
              expired = true;
              opts.dispatch({ type: "permission.expired", permissionId });
              opts.setActionFeedback("这个审批已失效");
              return;
            }
            throw err;
          }),
      );
      if (reply.ok && !expired) opts.setActionFeedback(permissionReplyFeedback(decision));
    } finally {
      setSubmittingPermissions((prev) => {
        const next = { ...prev };
        delete next[permissionId];
        return next;
      });
    }
  };

  const canForkSession = createMemo(
    () =>
      opts.ready() &&
      !!opts.activeSession() &&
      supportsRpcMethod(
        opts.state().connection.advertisedMethods,
        opts.state().connection.unsupportedMethods,
        "session.fork",
      ),
  );

  const handleForkSession = async (fromSeq?: string, label?: string) => {
    const s = opts.activeSession();
    if (!s || forking()) return;
    if (!canForkSession()) {
      opts.setActionFeedback("当前服务暂未开启会话分支功能");
      return;
    }
    setForking(true);
    try {
      const baseTitle = (s.title || "会话").replace(/^⑂\s*分支：/, "");
      const title = `⑂ 分支：${baseTitle}${label ? ` (${label})` : ""}`;
      const res = await opts.safeRpc(() =>
        forkSessionRpc(opts.client, {
          session_id: s.session_id,
          ...(fromSeq ? { from_seq: fromSeq } : {}),
          title,
        }),
      );
      if (res.ok && res.value?.session_id) {
        const newId = res.value.session_id;
        opts.setSessionFilter("active");
        opts.dispatch({ type: "session.select", sessionId: newId, title: res.value.title ?? title });
        opts.leaveSettings();
        void opts.refreshSessionDirectory();
        opts.setActionFeedback(`已创建独立分支「${res.value.title ?? title}」（共享 KV-Cache 前缀）`);
      }
    } finally {
      setForking(false);
    }
  };

  const purgeChoiceCache = (sid: string) => {
    setSessionChoices((prev) => {
      if (!(sid in prev)) return prev;
      const next = { ...prev };
      delete next[sid];
      return next;
    });
  };

  return {
    creating,
    createModalOpen,
    setCreateModalOpen,
    createUltra,
    setCreateUltra,
    createTitle,
    setCreateTitle,
    createWsMode,
    setCreateWsMode,
    createWsSelected,
    setCreateWsSelected,
    createWsCustom,
    setCreateWsCustom,
    createError,
    setCreateError,
    homeWorkspace,
    setHomeWorkspacePick,
    archivingId,
    deleteTarget,
    setDeleteTarget,
    deletingSession,
    renameTarget,
    setRenameTarget,
    renameText,
    setRenameText,
    renaming,
    updatingSession,
    forking,
    submittingPermissions,
    currentTarget,
    createDefaultSession,
    openCreateModal,
    handleConfirmCreateSession,
    handleArchiveToggle,
    requestDeleteSession,
    confirmDeleteSession,
    requestRename,
    confirmRename,
    changeSession,
    handleTogglePin,
    handlePermissionReply,
    handleForkSession,
    purgeChoiceCache,
  };
}
