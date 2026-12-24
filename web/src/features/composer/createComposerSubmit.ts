import { batch, createEffect, createMemo, createSignal } from "solid-js";
import { ARCHIVED_SEND_HINT, explainError } from "../../lib/errors.ts";
import { omitKey } from "../../lib/record.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError, RpcUnconfirmedError } from "../../rpc/codec.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import {
  type ComposerSendParams,
  interruptTurn,
  isTransientDisconnectError,
  sendComposerDraft,
} from "../../rpc/turn.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { StateAction } from "../../state/actions.ts";
import type { SessionRevisions } from "../../state/revisions.ts";
import type {
  AppState,
  AuthSessionInfo,
  DurableEvent,
  SessionView,
  TierBindingTarget,
  TimelineMessage,
} from "../../types.ts";
import { visionNotice } from "../attachments/attachments.ts";
import { createAttachmentDrafts } from "../attachments/createAttachmentDrafts.ts";
import { modelVisionSupport, providerAvailability } from "../providers/providerStatus.ts";
import type { SentMark } from "../runs/runStatus.ts";
import { CONTINUE_TEXT } from "../runs/truncation.ts";
import type { ComposerDrafts, SubmittedDraft } from "./composerDrafts.ts";
import type { FirstSession } from "./firstSession.ts";
import { acquireSendSlot, isSendSlotActive, reconcilePendingSends, releaseSendSlot } from "./pendingSends.ts";

export type PendingSend = {
  draft: SubmittedDraft;
  params: ComposerSendParams;
  /** The last event known when the message left; a later one answers it. */
  afterSeq: string;
  commandId: string;
  deviceId: string;
};

export const ROUTE_CHECKING_HINT = "正在检查当前模型的登录状态，草稿会保留";
export const UNCONFIRMED_SEND_HINT = "送达未确认；连接恢复后可重试确认上一条，当前草稿会保留";

export function createComposerSubmit(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  running: () => boolean;
  view: () => "chat" | "settings";
  authSession: () => AuthSessionInfo | null;
  activeSession: () => SessionView | null;
  activeSessionId: () => string | null;
  activeArchived: () => boolean;
  creating: () => boolean;
  providers: () => ProviderStatus[];
  catalogState: () => "pending" | "loaded" | "unknown";
  checkWaitExpired: () => boolean;
  providerStatus: (id: string) => ProviderStatus | undefined;
  currentTarget: () => TierBindingTarget;
  isUnsupported: (method: string) => boolean;
  firstSession: FirstSession;
  composerDrafts: ComposerDrafts;
  sessionRevisions: SessionRevisions;
  homeWorkspace: () => string;
  createDefaultSession: (deviceId: string) => Promise<{ sessionId: string; title: string; seq: string } | undefined>;
  refreshSessionDirectory: () => Promise<boolean>;
  setSessionFilter: (f: "active" | "archived" | "all") => void;
  setSheet: (sheet: null | "sessions" | "controls" | "quota") => void;
  actionFeedback: () => string;
  setActionFeedback: (msg: string | ((prev: string) => string)) => void;
  getDraftOwner: () => string | undefined;
}) {
  const composerDrafts = opts.composerDrafts;
  const [composerComposing, setComposerComposing] = createSignal(false);
  const [delivery, setDelivery] = createSignal<"queue" | "steer">("queue");
  const [sendingSessions, setSendingSessions] = createSignal<Record<string, number>>({});
  const [sendingSince, setSendingSince] = createSignal<Record<string, SentMark>>({});
  const [unconfirmedSends, setUnconfirmedSends] = createSignal(new Map<string, PendingSend>());
  const forgetUnconfirmed = (sid: string) =>
    setUnconfirmedSends((sends) => (sends.has(sid) ? new Map([...sends].filter(([id]) => id !== sid)) : sends));
  const [stopInFlight, setStopInFlight] = createSignal<{ sessionId: string; runId: string }>();
  const [continuing, setContinuing] = createSignal(false);

  const draftSession = createMemo(() => opts.state().activeSessionId ?? undefined);
  const composerText = () => composerDrafts.get(draftSession());
  const setComposerText = (text: string) => composerDrafts.set(draftSession(), text);
  const isSessionSending = (sid = draftSession()) => isSendSlotActive(sendingSessions(), sid);
  const sending = () => isSessionSending("") || isSessionSending();
  const keepHome = () => !draftSession() && (!!composerDrafts.get(undefined) || isSessionSending(""));
  const stopping = () => !!stopInFlight() && stopInFlight()?.runId === opts.activeSession()?.activeRunId;

  const attachmentDrafts = createAttachmentDrafts(
    () => opts.activeSession()?.session_id,
    () => opts.authSession()?.csrf_token ?? "",
    (m) => opts.setActionFeedback(m),
  );

  const currentUnconfirmedSend = createMemo(() => {
    const pending = unconfirmedSends().get(draftSession() ?? "");
    return pending?.deviceId === opts.state().connection.device?.id ? pending : undefined;
  });

  const routeChecking = createMemo(
    () =>
      opts.ready() &&
      !opts.activeSession()?.archived &&
      !currentUnconfirmedSend() &&
      (opts.catalogState() === "pending" ||
        (opts.catalogState() === "loaded" &&
          !opts.checkWaitExpired() &&
          providerAvailability(opts.providerStatus(opts.currentTarget().provider_id)) === "checking")),
  );

  createEffect(() => {
    if (!routeChecking()) opts.setActionFeedback((prev) => (prev === ROUTE_CHECKING_HINT ? "" : prev));
  });

  const imageNotice = () => {
    const t = opts.currentTarget();
    const prov = opts.providers().find((p) => p.provider_id === t.provider_id);
    return visionNotice(
      prov?.kind ?? "",
      t.model_id,
      modelVisionSupport(prov, t.model_id, opts.state().availableModels),
      opts.state().features?.agy_gateway,
    );
  };

  const blockedSendMessage = (reason: "sending" | "disconnected" | "unsupported" | "route"): string => {
    if (reason === "route") return ROUTE_CHECKING_HINT;
    if (reason === "sending") return "上一条消息仍在发送中，请等待服务端确认后再发";
    if (reason === "disconnected") {
      return opts.state().connection.status === "connecting"
        ? "正在连接服务，当前消息未发出，请连接恢复后重试"
        : "连接已断开，当前消息未发出，请等待重连后重试";
    }
    return "当前服务不支持发送消息，未发出";
  };

  const reconcileUnconfirmedSends = (events: readonly DurableEvent[]) => {
    const current = unconfirmedSends();
    if (current.size === 0 || events.length === 0) return;
    const { remaining, confirmed } = reconcilePendingSends(current, events);
    if (confirmed.length === 0) return;
    setUnconfirmedSends(remaining);
    for (const { sessionId, entry } of confirmed) {
      composerDrafts.confirm(entry.draft, attachmentDrafts.remove);
      if ((draftSession() ?? "") === sessionId && opts.actionFeedback() === UNCONFIRMED_SEND_HINT) {
        opts.setActionFeedback("");
      }
    }
  };

  /** 送达未确认：留下原命令，等事件回执或用户重试 / Delivery unknown: keep the command until an event confirms it or the user retries. */
  const keepUnconfirmed = (sid: string, attempt: PendingSend) => {
    setUnconfirmedSends((old) => new Map(old).set(sid, attempt));
    reconcileUnconfirmedSends(opts.state().sessions[sid]?.events ?? []);
    if (unconfirmedSends().has(sid)) opts.setActionFeedback(UNCONFIRMED_SEND_HINT);
  };

  const restoreWithdrawnDraft = (message: TimelineMessage) => {
    const sid = message.session_id;
    if (
      sid !== opts.activeSessionId() ||
      opts.view() !== "chat" ||
      opts.activeArchived() ||
      message.contentDeferred ||
      message.attachments?.length
    ) {
      opts.setActionFeedback("当前无法恢复这条消息，请切回原会话并检查正文或附件。");
      return;
    }
    if (
      currentUnconfirmedSend() ||
      composerComposing() ||
      isSessionSending(sid) ||
      attachmentDrafts.items().length ||
      !composerDrafts.restoreEmpty(sid, message.text)
    ) {
      opts.setActionFeedback("当前有草稿或发送操作，未覆盖。可以复制原文。");
      return;
    }
    opts.setActionFeedback("已恢复到草稿，未发送");
  };

  const handleSendTurn = async (e: Event) => {
    e.preventDefault();
    if (sending()) {
      opts.setActionFeedback(blockedSendMessage("sending"));
      return;
    }
    if (!opts.ready()) {
      opts.setActionFeedback(blockedSendMessage("disconnected"));
      return;
    }
    if (opts.isUnsupported("turn.send")) {
      opts.setActionFeedback(blockedSendMessage("unsupported"));
      return;
    }
    const s = opts.activeSession();
    const retry = currentUnconfirmedSend();
    const attachments = attachmentDrafts.items();
    if (!retry) {
      if (routeChecking()) {
        opts.setActionFeedback(ROUTE_CHECKING_HINT);
        return;
      }
      if (s?.archived) {
        opts.setActionFeedback(ARCHIVED_SEND_HINT);
        return;
      }
      if (!composerText().trim() && !attachments.length) {
        opts.setActionFeedback("请输入消息或添加附件后再发送");
        return;
      }
      if (!attachmentDrafts.ready()) {
        opts.setActionFeedback("请等待上传完成，或重试失败的附件");
        return;
      }
      if (
        attachments.some((a) => a.file.type.startsWith("image/")) &&
        imageNotice() &&
        !imageNotice()?.startsWith("图片未送达")
      ) {
        opts.setActionFeedback(imageNotice()!);
        return;
      }
    }
    const connection = opts.client.initResult;
    if (!connection?.device.id || connection.device.id !== opts.authSession()?.device_id) {
      opts.setActionFeedback("登录状态已变化，消息未发出。请重新连接。");
      return;
    }
    if (!s && opts.creating()) {
      opts.setActionFeedback("正在创建会话，请等待完成后再发送。");
      return;
    }
    const sendOwner = opts.getDraftOwner();
    let draft =
      retry?.draft ??
      composerDrafts.capture(
        s?.session_id,
        attachments.map((a) => a.key),
      );
    let attachmentIds = attachments.flatMap((a) => (a.uploaded ? [a.uploaded.id] : []));
    const submittedDelivery = delivery();
    let sendSessionKey = s?.session_id ?? "";
    setSendingSessions((v) => acquireSendSlot(v, sendSessionKey));
    const SLOW_SEND_HINT = "正在等待服务端确认发送（若正在同步历史会稍候），请勿重复提交…";
    const slowTimer = setTimeout(() => {
      if (isSessionSending(sendSessionKey) && (draftSession() ?? "") === sendSessionKey) {
        opts.setActionFeedback(SLOW_SEND_HINT);
      }
    }, 3000);
    try {
      if (!s) {
        const workspace = opts.homeWorkspace();
        const created = await opts.createDefaultSession(connection.device.id);
        if (!created) return;
        if (sendOwner !== opts.getDraftOwner() || connection.device.id !== opts.authSession()?.device_id) {
          opts.setActionFeedback("登录设备已变化，未继续发送。");
          return;
        }
        const sid = created.sessionId;
        const switched = !!draftSession() && draftSession() !== sid;
        const canContinue = !switched && workspace === opts.homeWorkspace() && opts.view() === "chat";
        opts.sessionRevisions.acknowledge(sid, created.seq);
        batch(() => {
          if (composerDrafts.moveUnassigned(sid)) draft = { ...draft, session: sid };
          setSendingSessions((v) => acquireSendSlot(releaseSendSlot(v, sendSessionKey), sid));
          sendSessionKey = sid;
          if (switched) return;
          opts.setSessionFilter("active");
          opts.dispatch({ type: "session.select", sessionId: sid, title: created.title });
          if (canContinue) opts.setSheet(null);
        });
        if (!canContinue || connection !== opts.client.initResult || !opts.ready()) {
          void attachmentDrafts.adopt(sid).catch(() => {});
          opts.setActionFeedback(`已创建「${created.title}」，消息未发出，请回到该会话核对草稿后发送。`);
          if (opts.ready()) void opts.refreshSessionDirectory();
          return;
        }
        void opts.refreshSessionDirectory();
        if (attachments.some((a) => a.status === "staged")) {
          try {
            attachmentIds = [...attachmentIds, ...(await attachmentDrafts.adopt(sid))];
          } catch {
            opts.setActionFeedback(
              `已创建「${created.title}」，但附件上传失败，消息未发出；在附件上点“重试”后再发送。`,
            );
            return;
          }
        }
      }
      const sid = sendSessionKey;
      const attempt: PendingSend = retry ?? {
        draft,
        deviceId: connection.device.id,
        commandId: randomUuid(),
        afterSeq: s?.lastSeq ?? opts.sessionRevisions.next(sid, opts.state().sessions[sid]?.lastSeq ?? "0"),
        params: {
          session_id: sid,
          text: draft.text,
          attachments: attachmentIds,
          delivery: submittedDelivery,
        },
      };
      const forget = () => forgetUnconfirmed(sid);
      opts.setActionFeedback("");
      setSendingSince((v) => ({ ...v, [sid]: { atMs: Date.now(), afterSeq: attempt.afterSeq } }));
      composerDrafts.submitting(draft);
      try {
        await sendComposerDraft(
          opts.client,
          attempt.params,
          () => {
            if (sendOwner === opts.getDraftOwner()) composerDrafts.confirm(draft, attachmentDrafts.remove);
          },
          attempt.commandId,
          {
            onWaiting: () => {
              if (sendOwner === opts.getDraftOwner()) opts.setActionFeedback("部署切换中，稍后自动发送");
            },
          },
        );
        if (sendOwner !== opts.getDraftOwner()) return;
        forget();
        opts.setActionFeedback((prev) =>
          prev === SLOW_SEND_HINT || prev === blockedSendMessage("sending") ? "" : prev,
        );
      } catch (err) {
        if (sendOwner !== opts.getDraftOwner()) return;
        setSendingSince((v) => {
          const n = { ...v };
          delete n[sid];
          return n;
        });
        if (
          err instanceof RpcUnconfirmedError ||
          isTransientDisconnectError(err) ||
          (retry && !(err instanceof RpcError))
        ) {
          keepUnconfirmed(sid, attempt);
        } else {
          forget();
          composerDrafts.notSent(draft);
          if (!(err instanceof RpcError && err.isCapabilityUnsupported)) {
            opts.dispatch({
              type: "notice.push",
              message: err instanceof RpcError ? `${err.method}: ${err.message}` : String(err),
            });
          }
          opts.setActionFeedback(retry ? "无法确认上一条消息，请查看错误提示" : "发送失败，请查看错误提示后重试");
        }
      }
    } finally {
      clearTimeout(slowTimer);
      setSendingSessions((v) => releaseSendSlot(v, sendSessionKey));
    }
  };

  const handleStopRun = async () => {
    const s = opts.activeSession(),
      auth = opts.authSession();
    if (!s?.activeRunId || !auth || stopping()) return;
    const stop = { sessionId: s.session_id, runId: s.activeRunId };
    setStopInFlight(stop);
    opts.setActionFeedback("正在停止…");
    try {
      const res = await opts.safeRpc(() => interruptTurn(stop.sessionId, stop.runId, auth.csrf_token));
      if (stopInFlight() !== stop || opts.activeSession()?.session_id !== stop.sessionId) return;
      if (opts.activeSession()?.activeRunId !== stop.runId) {
        opts.setActionFeedback((prev) => (prev === "正在停止…" ? "回合已结束" : prev));
      } else if (!res.ok) {
        opts.setActionFeedback("未能确认停止，请重试");
      } else if (res.value.status === "already_terminal") {
        opts.setActionFeedback("回合已结束，等待同步");
        if (opts.client.isConnected) void opts.refreshSessionDirectory();
      } else {
        opts.setActionFeedback("已发送停止请求，正在收尾");
      }
    } finally {
      if (stopInFlight() === stop) setStopInFlight(undefined);
    }
  };

  const sendContinue = async () => {
    const s = opts.activeSession();
    if (!s || continuing() || opts.running() || sending() || s.archived || currentUnconfirmedSend()) return;
    if (!opts.ready() || opts.isUnsupported("turn.send")) {
      opts.setActionFeedback(blockedSendMessage(!opts.ready() ? "disconnected" : "unsupported"));
      return;
    }
    const sid = s.session_id;
    const sendOwner = opts.getDraftOwner();
    const attempt: PendingSend = {
      // 版本 0 不属于任何草稿，确认后不会清掉用户正在写的内容 / Version 0 matches no draft, so confirming never clears what the user is typing.
      draft: { session: sid, text: CONTINUE_TEXT, version: 0, attachmentKeys: [] },
      deviceId: opts.client.initResult?.device.id ?? "",
      commandId: randomUuid(),
      afterSeq: s.lastSeq ?? opts.sessionRevisions.next(sid, "0"),
      params: {
        session_id: sid,
        text: CONTINUE_TEXT,
        attachments: [],
        delivery: "queue",
      },
    };
    setContinuing(true);
    setSendingSessions((v) => acquireSendSlot(v, sid));
    try {
      await sendComposerDraft(opts.client, attempt.params, () => {}, attempt.commandId);
    } catch (err) {
      if (sendOwner !== opts.getDraftOwner()) return;
      if (err instanceof RpcUnconfirmedError || isTransientDisconnectError(err)) keepUnconfirmed(sid, attempt);
      else opts.setActionFeedback("“继续”未发出：" + explainError(err));
    } finally {
      setSendingSessions((v) => releaseSendSlot(v, sid));
      setContinuing(false);
    }
  };

  const resetAllDraftState = () => {
    opts.firstSession.reset();
    setUnconfirmedSends(new Map());
    setSendingSince({});
    attachmentDrafts.clearAll();
    composerDrafts.clearOwner();
  };

  const purgeSessionSendState = (sid: string) => {
    setSendingSince((prev) => omitKey(prev, sid));
    forgetUnconfirmed(sid);
  };

  return {
    composerDrafts,
    composerComposing,
    setComposerComposing,
    draftSession,
    composerText,
    setComposerText,
    attachmentDrafts,
    delivery,
    setDelivery,
    sendingSessions,
    isSessionSending,
    sending,
    keepHome,
    sendingSince,
    unconfirmedSends,
    currentUnconfirmedSend,
    routeChecking,
    stopInFlight,
    stopping,
    continuing,
    imageNotice,
    blockedSendMessage,
    reconcileUnconfirmedSends,
    restoreWithdrawnDraft,
    handleSendTurn,
    handleStopRun,
    sendContinue,
    resetAllDraftState,
    purgeSessionSendState,
  };
}
