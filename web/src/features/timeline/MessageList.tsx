import { createMemo, For, type JSX, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { Icon } from "../../components/ui.tsx";
import { formatElapsed } from "../../lib/format/time.ts";
import { roleLabel } from "../../lib/labels.ts";
import { zhOnly } from "../../lib/text.ts";
import { createLogMemo } from "../../state/store.ts";
import type { DurableEvent, LiveBlock, SessionView, TimelineMessage } from "../../types.ts";
import { modelMismatch } from "../providers/providerStatus.ts";
import { formatThinkingTokensHint } from "../runs/runStatus.ts";
import { turnTruncation } from "../runs/truncation.ts";
import { MessageItem } from "./MessageItem.tsx";
import { orderMessagesByRun } from "./messageOrder.ts";
import { NotificationBody } from "./NotificationBody.tsx";
import { getSessionTimelineProjection } from "./projection.ts";
import { SlotWindow, slotInitiallyMounted, slotPinned } from "./renderWindow.ts";
import { loadedMessageRows, SessionFind } from "./SessionFind.tsx";
import { Thinking, thinkingFoldId } from "./Thinking.tsx";
import { TurnBody } from "./TurnBody.tsx";
import { callInBackground, callRunEnded, pendingTurnTails } from "./turnFlow.ts";
import { turnQuotaByRun } from "./turnQuota.ts";
import { WindowSlot } from "./WindowSlot.tsx";
import type { InputWithdrawal } from "./withdrawInput.ts";

export interface MessageListProps {
  finding?: boolean;
  onCloseFind?: () => void;
  session: SessionView | null;
  showTurnQuota?: boolean;
  turnQuotaReadings?: import("../../types.ts").TurnQuotaReadings;
  /** 最后一个回合被截断时发送“继续”；不碰输入框草稿 / Send "continue" for the last truncated turn without touching the draft. */
  onContinue?: () => void;
  continueBusy?: boolean;
  /** 断线：已加载的历史照常显示，没加载过的会话给出说明 / Offline: loaded history stays; unloaded sessions explain why. */
  offline?: boolean;
  live: LiveBlock[];
  loading?: boolean;
  noProvider: boolean;
  /** 没有选中会话时代替空状态的首页内容 / Shown instead of the empty state when no session is selected. */
  home?: JSX.Element;
  waiting: {
    seconds: number;
    phase: string | null;
    activity?: string;
    thinkingTokens?: number | null;
    lastOutputSeconds?: number | null;
  } | null;
  /** 主会话空闲但子代理在后台运行时的说明 / Idle note while background children run. */
  idleNote?: string | null;
  unsupported: (method: string) => boolean;
  onConfigure: () => void;
  onPin: (messageId: string, pinned: boolean) => void;
  onFork?: (msg: TimelineMessage) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => Promise<unknown> | void;
  onLoadReasoning?: (msg: TimelineMessage) => Promise<{ ok: boolean }>;
  onShowReceipt?: (sessionId: string, runId: string) => void;
  onSkipPrefetch: (sessionId: string, callId: string) => Promise<unknown>;
  onCancelInput?: (sessionId: string, inputId: string) => Promise<InputWithdrawal>;
  onRestoreWithdrawn?: (msg: TimelineMessage) => void;
  onRestoreFailed?: (msg: TimelineMessage) => void;
  onFeedback: (text: string) => void;
}

const isTurnInput = (m: TimelineMessage) => m.role === "user" || m.role === "system_notification";

const NOTABLE_STATUS = new Set(["failed", "uncertain", "partial", "interrupted", "cancelled"]);

/**
 * 只有工具调用、没有正文的中间步骤不单独占一块（工具折叠行已在本轮下方显示）/
 * Tool-call-only steps with no text are not rendered as empty blocks; the turn's tool rows cover them.
 */
export function hasVisibleContent(m: TimelineMessage): boolean {
  return (
    isTurnInput(m) ||
    !!m.text.trim() ||
    !!m.reasoning ||
    !!m.reasoningDeferred ||
    (m.rawThinkingTokens ?? 0) > 0 ||
    !!m.contentDeferred ||
    (m.failureReason !== "quota_paused" && NOTABLE_STATUS.has(m.status ?? "")) ||
    modelMismatch(m.selectedModel, m.actualModel)
  );
}

/** 消息时间线：按 message_id 渲染，流式更新不重建已有节点 / Timeline keyed by message_id. */
const EMPTY_EVENTS: DurableEvent[] = [];

const EMPTY_MESSAGES: TimelineMessage[] = [];

export function MessageList(props: MessageListProps) {
  const events = createLogMemo(() => props.session?.events ?? EMPTY_EVENTS);
  const rawMessages = createMemo(() => props.session?.messages ?? EMPTY_MESSAGES);
  const activeRunId = createMemo(() => props.session?.activeRunId ?? null);
  const pinnedItems = createMemo(() => props.session?.pinnedItems);
  const projection = createMemo(() => getSessionTimelineProjection(events()));
  const inputRunIds = () => projection().runIdsByUserTurn;
  const messages = createMemo(() => {
    const dismissed = projection().dismissedQuotaMessages;
    const visible = dismissed.size
      ? rawMessages().filter((m) => m.role !== "system_notification" || !dismissed.has(m.message_id))
      : rawMessages();
    return orderMessagesByRun(visible, events(), inputRunIds());
  });
  // Live, durable and legacy-final cards can use different layouts but share a fold viewport.
  const thinkingScroll = new Map<string, number>();
  const byId = createMemo(() => new Map(messages().map((m) => [m.message_id, m])));
  const turns = createMemo(() => {
    const p = projection();
    const rid = activeRunId();
    return {
      byOwner: p.byOwner,
      byAnchor: p.byAnchor,
      runOwners: p.runOwners,
      firstPartAnchor: p.firstPartAnchor,
      runningAnchor: rid ? p.runningAnchorByRun.get(rid) : undefined,
    };
  });
  /** 助手和工具消息归属的回合输入 / Turn input owning each assistant or tool message. */
  const owners = createMemo(() => {
    const map = new Map<string, string>();
    const runOwners = turns().runOwners;
    const idMap = byId();
    let owner = "";
    for (const m of messages()) {
      if (isTurnInput(m)) owner = m.message_id;
      else {
        const input = (m.run_id ? runOwners.get(m.run_id) : undefined) ?? owner;
        if (input && idMap.has(input)) map.set(m.message_id, input);
      }
    }
    return map;
  });
  const receiptLink = (runId: string | undefined) => {
    const sessionId = props.session?.session_id,
      open = props.onShowReceipt;
    return runId && sessionId && open ? () => open(sessionId, runId) : undefined;
  };
  /** 有持久分块的回合：正文由分块按 seq 穿插渲染，聚合消息只留页脚 / Turns rendered from durable parts. */
  const partTurns = () => projection().partTurns;
  const footers = createMemo(() => {
    const map = new Map<string, string>();
    const ownerMap = owners();
    const pTurns = partTurns();
    for (const m of messages()) {
      const o = ownerMap.get(m.message_id);
      if (o && pTurns.has(o) && m.role === "assistant") map.set(o, m.message_id);
    }
    return new Set(map.values());
  });
  const partMessageIds = () => projection().partMessageIds;
  const pending = createMemo(() => pendingTurnTails(projection(), props.live));
  const ids = createMemo(
    () => {
      const ownerMap = owners();
      const pTurns = partTurns();
      const footerSet = footers();
      return messages()
        .filter((m) => {
          const o = ownerMap.get(m.message_id);
          if (o && pTurns.has(o)) return footerSet.has(m.message_id);
          return hasVisibleContent(m);
        })
        .map((m) => m.message_id);
    },
    [],
    { equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]) },
  );
  const live = createMemo(() => {
    const partIds = partMessageIds();
    return new Map(
      props.live.filter((b) => !partIds.has(b.message_id) && (!!b.text || !!b.reasoning)).map((b) => [b.message_id, b]),
    );
  });
  const inputDelivery = () => projection().inputDelivery;
  const lastInput = createMemo(() => {
    const list = messages();
    const delivery = inputDelivery();
    for (let i = list.length - 1; i >= 0; i--) {
      const m = list[i];
      if (isTurnInput(m) && !delivery.has(m.message_id)) return m.message_id;
    }
    return undefined;
  });
  // 窗口化渲染：每个会话一份高度表 / Windowed rendering keeps one height table per session.
  const slotWindow = createMemo(() => {
    void props.session?.session_id;
    return new SlotWindow();
  });
  const activeTurnId = () => (props.session?.activeRunId ? (turns().runningAnchor ?? lastInput()) : undefined);
  /** 会话里最后一次结束是否被截断；只挂在最后一个回合下 / Truncation of the session's last finished run, shown under the last turn only. */
  const lastTruncation = createMemo(() => turnTruncation(events()));
  const lastTurnInput = createMemo(() => {
    const list = ids();
    for (let i = list.length - 1; i >= 0; i--) {
      const m = byId().get(list[i]);
      if (m && isTurnInput(m)) return m.message_id;
    }
    return undefined;
  });
  const userTurn = createMemo(() => {
    const turnsMap = new Map<string, number>();
    let n = 0;
    for (const m of messages()) if (m.role === "user") turnsMap.set(m.message_id, ++n);
    return turnsMap;
  });
  const pinned = createMemo(
    () => new Set((pinnedItems() ?? []).filter((p) => p.target_kind === "message").map((p) => p.target_id)),
  );
  const turnUsages = () => projection().turnUsages;
  const turnQuotas = createMemo(() =>
    props.showTurnQuota === false ? new Map<string, string[]>() : turnQuotaByRun(events(), props.turnQuotaReadings),
  );
  const failureReasonsByOwner = createMemo(() => {
    const map = new Map<string, Set<string>>();
    const ownerMap = owners();
    for (const m of messages()) {
      if ((m.status !== "failed" && m.status !== "uncertain") || !m.failureReason) continue;
      const owner = isTurnInput(m) ? m.message_id : ownerMap.get(m.message_id);
      if (!owner) continue;
      let set = map.get(owner);
      if (!set) {
        set = new Set();
        map.set(owner, set);
      }
      set.add(m.failureReason);
    }
    return map;
  });
  const filterTurnNotices = (anchorId: string, raw: string[] | undefined): string[] => {
    if (!raw?.length) return [];
    const shownFailures = failureReasonsByOwner().get(anchorId);
    return shownFailures ? raw.filter((message) => !shownFailures.has(message)) : raw;
  };
  const turnLeadingNoticesFor = (anchorId: string): string[] =>
    filterTurnNotices(anchorId, projection().leadingNoticesByAnchor.get(anchorId));
  const turnTailNoticesFor = (anchorId: string): string[] =>
    filterTurnNotices(anchorId, projection().tailNoticesByAnchor.get(anchorId));
  const tailNotices = createMemo(() => {
    const p = projection();
    return p.pendingAutoHandoffNotice ? [...p.orphanNotices, p.pendingAutoHandoffNotice] : p.orphanNotices;
  });
  const lastAssistantByRun = createMemo(() => {
    const map = new Map<string, string>();
    for (const id of ids()) {
      const m = byId().get(id);
      if (m?.role === "assistant" && m.run_id) map.set(m.run_id, id);
    }
    return map;
  });

  return (
    <>
      <Show when={props.finding}>
        <SessionFind
          rows={loadedMessageRows(ids(), byId(), footers(), turns().byAnchor, live())}
          close={() => props.onCloseFind?.()}
        />
      </Show>
      <Show when={props.noProvider}>
        <div class="empty-state">
          <Icon name="server" size={22} />
          <p>还没有可用的供应商，暂时无法发起对话。</p>
          <button type="button" class="btn-primary" onClick={props.onConfigure}>
            去配置供应商
          </button>
        </div>
      </Show>
      <Show
        when={ids().length > 0 || live().size > 0}
        fallback={
          <Show when={!props.noProvider}>
            <Show
              when={!props.loading || props.offline}
              fallback={
                <div class="empty-state" role="status">
                  <span class="spinner" aria-hidden="true" />
                  <p class="muted">正在加载历史消息…</p>
                </div>
              }
            >
              <Show
                when={!(props.offline && props.session)}
                fallback={
                  <div class="empty-state" role="status">
                    <p class="empty-title">离线</p>
                    <p class="muted">
                      这个会话的历史还没加载到本机，恢复连接后会自动加载。其他已打开过的会话仍可浏览。
                    </p>
                  </div>
                }
              >
                <Show when={props.session || !props.home} fallback={props.home}>
                  <div class="empty-state">
                    <p class="empty-title">{props.session ? "开始对话" : "未选择会话"}</p>
                    <p class="muted">
                      {props.session ? "在下方输入问题后发送。" : "选择一个会话，或直接输入消息自动新建。"}
                    </p>
                  </div>
                </Show>
              </Show>
            </Show>
          </Show>
        }
      >
        <For each={ids()}>
          {(id, index) => (
            <WindowSlot
              id={id}
              win={slotWindow()}
              initial={slotInitiallyMounted(index(), ids().length)}
              pinned={slotPinned(index(), ids().length, activeTurnId() === id)}
            >
              <Show when={byId().get(id)}>
                {(msg) => (
                  <>
                    <Show
                      when={msg().role !== "system_notification"}
                      fallback={
                        <article class="msg job-notification" data-message-id={id}>
                          <NotificationBody msg={msg()} onLoadFull={props.onLoadFull} />
                          <Show when={inputDelivery().get(id)?.label}>
                            {(label) => (
                              <div class="inline-note" role="status">
                                {label()}
                              </div>
                            )}
                          </Show>
                        </article>
                      }
                    >
                      <MessageItem
                        msg={msg()}
                        thinkingScroll={thinkingScroll}
                        footer={footers().has(id)}
                        turn={userTurn().get(id)}
                        deliveryLabel={inputDelivery().get(id)?.label}
                        cancelInputId={inputDelivery().get(id)?.cancelInputId}
                        onCancelInput={props.onCancelInput}
                        onRestoreWithdrawn={props.onRestoreWithdrawn}
                        onRestoreFailed={props.onRestoreFailed}
                        pinned={pinned().has(id)}
                        running={!!props.session?.activeRunId}
                        turnUsage={
                          msg().role === "assistant" && msg().run_id && lastAssistantByRun().get(msg().run_id!) === id
                            ? turnUsages().get(msg().run_id!)
                            : undefined
                        }
                        turnQuota={
                          msg().role === "assistant" && msg().run_id && lastAssistantByRun().get(msg().run_id!) === id
                            ? turnQuotas().get(msg().run_id!)
                            : undefined
                        }
                        unsupported={props.unsupported}
                        onPin={props.onPin}
                        onFork={props.onFork}
                        onRevert={props.onRevert}
                        onLoadFull={props.onLoadFull}
                        onLoadReasoning={props.onLoadReasoning}
                        onShowReceipt={
                          msg().role === "assistant" && msg().run_id && lastAssistantByRun().get(msg().run_id!) === id
                            ? receiptLink(msg().run_id!)
                            : undefined
                        }
                        onFeedback={props.onFeedback}
                      />
                    </Show>
                    <Show when={isTurnInput(msg())}>
                      <TurnBody
                        events={turns().byAnchor.get(id) ?? EMPTY_EVENTS}
                        pending={pending().get(id)}
                        thinkingScroll={thinkingScroll}
                        thinkingFoldId={(messageId) => {
                          const first = turns().firstPartAnchor.get(messageId);
                          const fold = thinkingFoldId(messageId);
                          return first && first !== id ? `${fold}:continuation:${id}` : fold;
                        }}
                        running={
                          !!props.session?.activeRunId &&
                          (turns().runningAnchor
                            ? turns().runningAnchor === id
                            : inputRunIds().get(id) === props.session.activeRunId ||
                              (inputRunIds().size === 0 && lastInput() === id))
                        }
                        idle={!props.session?.activeRunId}
                        runEnded={(callId) => callRunEnded(projection().callRuns, callId, activeRunId())}
                        inBackground={(callId) => callInBackground(projection().backgroundCalls, callId)}
                        fallbackUsage={(() => {
                          const rid = inputRunIds().get(id);
                          return rid && !lastAssistantByRun().has(rid) ? turnUsages().get(rid) : undefined;
                        })()}
                        fallbackQuota={(() => {
                          const rid = inputRunIds().get(id);
                          return rid && !lastAssistantByRun().has(rid) ? turnQuotas().get(rid) : undefined;
                        })()}
                        onShowReceipt={(() => {
                          const rid = inputRunIds().get(id);
                          return rid && !lastAssistantByRun().has(rid) ? receiptLink(rid) : undefined;
                        })()}
                        onSkipPrefetch={(callId) => props.onSkipPrefetch(msg().session_id, callId)}
                        leadingNotices={turnLeadingNoticesFor(id)}
                        notices={turnTailNoticesFor(id)}
                        truncation={
                          lastTurnInput() === id &&
                          lastTruncation() &&
                          inputRunIds().get(id) === lastTruncation()?.runId
                            ? lastTruncation()
                            : null
                        }
                        onContinue={
                          !props.session?.activeRunId && lastTurnInput() === id ? props.onContinue : undefined
                        }
                        continueBusy={props.continueBusy}
                      />
                    </Show>
                  </>
                )}
              </Show>
            </WindowSlot>
          )}
        </For>
        <For each={[...live().keys()]}>
          {(id) => (
            <Show when={live().get(id)}>
              {(block) => (
                <article
                  data-message-id={id}
                  class={`msg msg-${block().role === "user" ? "user" : "assistant"} live`}
                  title={`流式块 rev ${block().rev}`}
                >
                  <span class="sr-only">{roleLabel(block().role)}：</span>
                  <Thinking
                    reasoning={block().reasoning}
                    live
                    foldId={thinkingFoldId(id)}
                    scrollPositions={thinkingScroll}
                  />
                  <div class="msg-body">
                    <Markdown text={block().text} streaming />
                  </div>
                </article>
              )}
            </Show>
          )}
        </For>
      </Show>
      <For each={tailNotices()}>{(message) => <ErrorNote message={message} />}</For>
      <Show when={props.waiting}>
        {(w) => (
          <div class="run-status">
            {/* 活动在前，计时退后 / Activity leads; timings recede. */}
            <span class="act-dot is-running" aria-hidden="true" />
            <span role="status" class="run-activity">
              {w().activity ?? "思考中"}
              {formatThinkingTokensHint(w().activity ?? "思考中", w().thinkingTokens)}
              {w().phase ? ` · ${zhOnly(w().phase!)}` : ""}
            </span>
            <span class="run-elapsed">回合已运行 {formatElapsed(w().seconds)}</span>
            <Show when={typeof w().lastOutputSeconds === "number"}>
              <span class="t run-last">最后输出 {w().lastOutputSeconds} 秒前</span>
            </Show>
          </div>
        )}
      </Show>
      <Show when={!props.waiting && props.idleNote}>
        <div class="run-status run-idle" role="status">
          <span class="run-activity">{props.idleNote}</span>
        </div>
      </Show>
    </>
  );
}
