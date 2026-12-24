import {
  batch,
  createEffect,
  createMemo,
  createSignal,
  For,
  Index,
  type JSX,
  Match,
  on,
  onCleanup,
  onMount,
  Show,
  Switch,
} from "solid-js";
import { isServer } from "solid-js/web";
import { MessageAttachments } from "./AttachmentPicker.tsx";
import { copyText } from "./clipboard.ts";
import { adjustTimelineScroll, isTimelineFollowing, TIMELINE_UNFOLLOW_EVENT } from "./followScroll.ts";
import { INPUT_WITHDRAWN_LABEL, type InputWithdrawal } from "./inputCancelCore.ts";
import { copyMessageText } from "./interactionCore.ts";
import { Markdown } from "./Markdown.tsx";
import { SLOT_MARGIN_PX, SlotWindow, slotInitiallyMounted, slotPinned } from "./renderWindow.ts";
import { formatElapsed, formatThinkingTokensHint } from "./runStatusCore.ts";
import { createLogMemo, createQuiet } from "./state.tsx";
import { formatDurationMs } from "./subagentCore.ts";
import { Thinking } from "./Thinking.tsx";
import {
  cleanRationale,
  firstLine,
  isInteractiveTool,
  ReportLine,
  ToolActivity,
  ToolCard,
  toolActivity,
} from "./ToolActivity.tsx";
import { toolDisplayName } from "./toolOutputCore.ts";
import { groupTimeline } from "./toolTimeline.ts";
import { CONTINUE_TEXT, truncationLabel, turnTruncation } from "./truncationCore.ts";
import { turnClock } from "./visibility.ts";

/** 同一个滚动容器的所有槽位共用一个观察器，先集中读布局再集中写 DOM，避免布局抖动 /
 * One IntersectionObserver per scroll container; batch reads before writes to avoid layout thrashing. */
interface SlotObserverRecord {
  el: HTMLElement;
  isMounted: () => boolean;
  isPinned: () => boolean;
  setNear: (near: boolean) => void;
  setMounted: (mounted: boolean) => void;
  win: () => SlotWindow;
  id: () => string;
}
const slotObservers = new WeakMap<
  HTMLElement,
  { io: IntersectionObserver; records: Map<Element, SlotObserverRecord> }
>();
function observeSlot(root: HTMLElement, record: SlotObserverRecord): () => void {
  let shared = slotObservers.get(root);
  if (!shared) {
    const records = new Map<Element, SlotObserverRecord>();
    const io = new IntersectionObserver(
      (entries) => {
        // Phase 1: READS ONLY (use entry.boundingClientRect to avoid forced synchronous reflows).
        const toMount: Array<{ rec: SlotObserverRecord; slotTop: number; oldHeight: number }> = [];
        const toUnmount: Array<{ rec: SlotObserverRecord; height: number }> = [];
        for (const entry of entries) {
          const rec = records.get(entry.target);
          if (!rec) continue;
          rec.setNear(entry.isIntersecting);
          if (entry.isIntersecting) {
            if (!rec.isMounted()) {
              toMount.push({
                rec,
                slotTop: entry.boundingClientRect.top,
                oldHeight: entry.boundingClientRect.height,
              });
            }
          } else if (rec.isMounted() && !rec.isPinned() && !rec.el.querySelector(".history-jump-focus")) {
            toUnmount.push({ rec, height: entry.boundingClientRect.height });
          }
        }
        if (toMount.length === 0 && toUnmount.length === 0) return;
        const viewTop = toMount.length > 0 ? root.getBoundingClientRect().top : 0;
        const atBottom =
          toMount.length > 0 &&
          isTimelineFollowing(root) &&
          root.scrollHeight - root.clientHeight - root.scrollTop <= 4;

        // Phase 2: WRITES ONLY inside one Solid batch.
        batch(() => {
          for (const item of toUnmount) {
            item.rec.win().unmount(item.rec.id(), item.height);
            item.rec.setMounted(false);
          }
          for (const item of toMount) {
            item.rec.setMounted(true);
          }
        });

        // Phase 3: SINGLE post-mount measure pass & single scrollTop write.
        if (toMount.length > 0) {
          let totalAdjust = 0;
          for (const item of toMount) {
            totalAdjust += item.rec
              .win()
              .mount(item.rec.id(), item.rec.el.getBoundingClientRect().height, item.slotTop, viewTop, item.oldHeight);
          }
          if (atBottom) adjustTimelineScroll(root, root.scrollHeight);
          else if (totalAdjust) adjustTimelineScroll(root, Math.max(0, root.scrollTop + totalAdjust));
        }
      },
      { root, rootMargin: `${SLOT_MARGIN_PX}px 0px` },
    );
    shared = { io, records };
    slotObservers.set(root, shared);
  }
  const current = shared;
  current.records.set(record.el, record);
  current.io.observe(record.el);
  return () => {
    current.io.unobserve(record.el);
    current.records.delete(record.el);
  };
}

/**
 * 同步挂载视口及上方缓冲区内尚未渲染的槽位（用于加载更早历史后消除占位闪烁）/
 * Synchronously mount unmounted slots near the viewport (eliminates placeholder flash after prepending older history).
 */
export function revealNearSlots(root: HTMLElement, marginAbove = 800, marginBelow = 200): number {
  const shared = slotObservers.get(root);
  if (!shared) return 0;
  const view = root.getBoundingClientRect();
  const minTop = view.top - marginAbove;
  const maxBottom = view.bottom + marginBelow;
  const toMount: SlotObserverRecord[] = [];
  for (const rec of shared.records.values()) {
    if (rec.isMounted()) continue;
    const rect = rec.el.getBoundingClientRect();
    if (rect.bottom >= minTop && rect.top <= maxBottom) {
      toMount.push(rec);
    }
  }
  if (toMount.length === 0) return 0;
  batch(() => {
    for (const rec of toMount) {
      rec.setNear(true);
      rec.setMounted(true);
    }
  });
  for (const rec of toMount) {
    rec.win().record(rec.id(), rec.el.getBoundingClientRect().height);
  }
  return toMount.length;
}

const SLOT_REVEAL_EVENT = "minar-slot-reveal";

/**
 * 找到某条消息的节点；它若是窗口化留下的占位，先同步渲染成真正的消息再返回 /
 * Find a message node; a windowed placeholder is rendered synchronously first.
 */
export function revealMessage(root: ParentNode, messageId: string): HTMLElement | null {
  // 跳转意味着离开贴底跟随，先通知再展开，否则内容变高会把视口拉回底部 / A jump leaves bottom-follow; signal it before reveal so growth does not snap back.
  (root instanceof Element ? root.closest(".messages-scroll") : null)?.dispatchEvent(
    new Event(TIMELINE_UNFOLLOW_EVENT),
  );
  const selector = `[data-message-id="${CSS.escape(messageId)}"]`;
  const first = root.querySelector<HTMLElement>(selector);
  if (!first?.classList.contains("msg-slot-idle")) return first;
  first.parentElement?.dispatchEvent(new Event(SLOT_REVEAL_EVENT));
  return (
    [...root.querySelectorAll<HTMLElement>(selector)].find((el) => !el.classList.contains("msg-slot-idle")) ??
    root.querySelector<HTMLElement>(selector)
  );
}

/**
 * 时间线的一个槽位：靠近视口才渲染内容，远离时换成等高占位（带 data-message-id，历史搜索跳转仍能定位）。
 * 末尾和运行中的回合常驻；服务端渲染或没有 IntersectionObserver 时全部渲染。
 * One timeline slot: content renders near the viewport and collapses to a same-height placeholder (keeping data-message-id
 * so history jumps still land) when far away. Tail and running turns stay mounted; SSR renders everything.
 */
function WindowSlot(props: { id: string; win: SlotWindow; initial: boolean; pinned: boolean; children: JSX.Element }) {
  if (isServer || typeof IntersectionObserver === "undefined") return <div class="msg-slot">{props.children}</div>;
  const [mounted, setMounted] = createSignal(props.initial || props.pinned);
  // Keep the last intersection independent of pinning: unpinning produces no new IO event.
  let near = props.initial;
  let el!: HTMLDivElement;
  let root: HTMLElement | null = null;
  const show = () => {
    if (mounted()) return;
    const rect = el.getBoundingClientRect();
    const slotTop = rect.top;
    const oldHeight = rect.height;
    const viewTop = root ? root.getBoundingClientRect().top : 0;
    // 贴底跟随时补偿后要重新贴底，否则 TimelineFollow 会当成用户上滚 / While following the bottom, stay at the bottom after the change.
    const atBottom = !!root && isTimelineFollowing(root) && root.scrollHeight - root.clientHeight - root.scrollTop <= 4;
    setMounted(true);
    const adjust = props.win.mount(props.id, el.getBoundingClientRect().height, slotTop, viewTop, oldHeight);
    if (!root) return;
    if (atBottom) adjustTimelineScroll(root, root.scrollHeight);
    else if (adjust) adjustTimelineScroll(root, Math.max(0, root.scrollTop + adjust));
  };
  const hide = () => {
    // 查找/跳转刚展开的目标不收回：展开前排队的离开视口回调会晚到 / Keep a just-revealed jump target; a stale "far" IO callback can arrive after reveal.
    if (!mounted() || props.pinned || el.querySelector(".history-jump-focus")) return;
    props.win.unmount(props.id, el.getBoundingClientRect().height);
    setMounted(false);
  };
  onMount(() => {
    root = el.closest<HTMLElement>(".messages-scroll");
    // 跳转时同步渲染：revealMessage 发这个事件 / Synchronous reveal for jumps.
    el.addEventListener(SLOT_REVEAL_EVENT, show);
    onCleanup(() => el.removeEventListener(SLOT_REVEAL_EVENT, show));
    if (!root) {
      setMounted(true);
      return;
    }
    onCleanup(
      observeSlot(root, {
        el,
        isMounted: mounted,
        isPinned: () => props.pinned,
        setNear: (isNear) => {
          near = isNear;
        },
        setMounted,
        win: () => props.win,
        id: () => props.id,
      }),
    );
    createEffect(
      on(
        () => props.pinned,
        (pinned) => {
          if (pinned) show();
          else if (!near) hide();
        },
        { defer: true },
      ),
    );
  });
  return (
    <div class="msg-slot" ref={el} data-slot={mounted() ? "live" : "idle"}>
      <Show
        when={mounted()}
        fallback={
          <div
            class="msg-slot-idle"
            data-message-id={props.id}
            style={{ height: `${props.win.placeholder(props.id)}px` }}
          />
        }
      >
        {props.children}
      </Show>
    </div>
  );
}

import { formatMessageTime } from "./messageTime.ts";
import { showTimePref, zhOnly } from "./prefs.ts";
import { explainError, modelMismatch } from "./providerCore.ts";
import { squashInfo, squashLabel } from "./squashCore.ts";
import { blockerSummary, createTurnAuxScanner, SAFETY_RETRY_CODES, safetyBlockReason } from "./stateCore.ts";
import {
  callInBackground,
  callRunEnded,
  type FlowSegment,
  formatTurnUsage,
  type GroupChildSegment,
  getSessionTimelineProjection,
  isQuotaWrapFinish,
  isWindowSwitch,
  orderMessagesByRun,
  pendingTurnTails,
  resolveGroupFoldKey,
  TURN_QUOTA_HINT,
  turnFlow,
  turnQuotaByRun,
  windowSwitchDetail,
} from "./turnCore.ts";
import type { DurableEvent, LiveBlock, SessionView, TimelineMessage, TurnUsageSummary } from "./types.ts";
import { Icon, type MenuItem, MoreMenu } from "./ui.tsx";
import { isFoldOpen, setFoldOpen } from "./uiCore.ts";

const ROLE_LABELS: Record<string, string> = { user: "你", assistant: "助手", system: "系统", tool: "工具" };
export const roleLabel = (role: string | undefined) => ROLE_LABELS[role ?? "assistant"] ?? role ?? "助手";
const thinkingFoldId = (messageId: string) => `think:${messageId}`;

export interface MessageListProps {
  finding?: boolean;
  onCloseFind?: () => void;
  session: SessionView | null;
  showTurnQuota?: boolean;
  turnQuotaReadings?: import("./types.ts").TurnQuotaReadings;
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

// Trust only the envelope: raw tool output can look like a failure even on success.
function backgroundJob(m: TimelineMessage): string | undefined {
  const job = m.notification;
  if (job?.kind !== "job.bridge" || (job.job_kind !== "run_code" && job.job_kind !== "exec")) return;
  const status =
    new Map([
      ["succeeded", "执行成功"],
      ["failed", "执行失败"],
      ["interrupted", "已中断"],
      ["cancelled", "已取消"],
      ["timed_out", "已超时"],
    ]).get(job.status) ?? "有新结果";
  return `${job.job_kind} · ${status}${Number.isInteger(job.exit_code) ? " · 退出码 " + job.exit_code : ""}`;
}

function NotificationBody(props: { msg: TimelineMessage; onLoadFull: MessageListProps["onLoadFull"] }) {
  const job = createMemo(() => backgroundJob(props.msg));
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <div class="msg-meta">
        <span class="role">{job() ? "后台任务" : "系统通知"}</span>
        <MessageTime at={props.msg.at_ms} />
      </div>
      <Show when={job()} fallback={<div>{props.msg.text}</div>}>
        {(summary) => (
          <>
            <div>{summary()}</div>
            <details class="raw" onToggle={(e) => setOpen(e.currentTarget.open)}>
              <summary>查看原始输出</summary>
              <Show when={open()}>
                <pre>{props.msg.text}</pre>
                <Show when={props.msg.contentDeferred}>
                  <button type="button" class="btn-link" onClick={() => void props.onLoadFull(props.msg)}>
                    加载完整正文
                  </button>
                </Show>
              </Show>
            </details>
          </>
        )}
      </Show>
    </>
  );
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

interface FindRow {
  slot: string;
  part?: string;
  text: string;
}

/** Index the displayed bodies, not the DOM or the duplicate final-message footers. */
export function loadedMessageRows(
  ids: string[],
  messages: Map<string, TimelineMessage>,
  footers: Set<string>,
  turns: Map<string, DurableEvent[]>,
  live: Map<string, LiveBlock>,
): FindRow[] {
  const rows: FindRow[] = [];
  for (const slot of ids) {
    const text = messages.get(slot)?.text;
    if (text && !footers.has(slot)) rows.push({ slot, text });
    const events = turns.get(slot);
    if (!events?.some((e) => e.type === "message.part")) continue;
    for (const segment of turnFlow(events)) {
      if (segment.kind === "text") rows.push({ slot, part: segment.key, text: segment.text });
    }
  }
  for (const [slot, block] of live) if (block.text) rows.push({ slot, text: block.text });
  return rows;
}

function SessionFind(props: { rows: FindRow[]; close: () => void }) {
  let bar!: HTMLDivElement;
  const [query, setQuery] = createSignal("");
  const [index, setIndex] = createSignal(0);
  const rows = createMemo(() => props.rows);
  const hits = createMemo(() => {
    const q = query().trim().toLowerCase();
    return q ? rows().filter((row) => row.text.toLowerCase().includes(q)) : [];
  });
  const current = () => Math.min(index(), hits().length - 1);
  const move = (by: number) => {
    const n = hits().length;
    if (n) setIndex((current() + by + n) % n);
  };
  const selected = createMemo(() => hits()[current()], undefined, {
    equals: (a, b) => a?.slot === b?.slot && a?.part === b?.part,
  });
  createEffect(() => {
    const hit = selected();
    if (!hit) return;
    let target: HTMLElement | null = null;
    const frame = requestAnimationFrame(() => {
      const root = bar.closest(".timeline-content");
      if (!root) return;
      const message = revealMessage(root, hit.slot);
      if (!message) return;
      target = hit.part
        ? (message.closest(".msg-slot")?.querySelector<HTMLElement>(`[data-flow-part="${CSS.escape(hit.part)}"]`) ??
          message)
        : message;
      const fold = target.querySelector<HTMLDetailsElement>("details.tool-result, details.raw");
      if (fold) fold.open = true;
      target.classList.add("history-jump-focus");
      target.scrollIntoView({ block: "center" });
    });
    onCleanup(() => {
      cancelAnimationFrame(frame);
      target?.classList.remove("history-jump-focus");
    });
  });
  return (
    <div
      class="session-find"
      ref={bar}
      role="search"
      aria-label="会话内查找"
      onKeyDown={(e) => {
        if (e.isComposing) return;
        if (e.key === "Escape") {
          e.preventDefault();
          props.close();
        }
        if (e.key === "Enter" && e.target instanceof HTMLInputElement) {
          e.preventDefault();
          move(e.shiftKey ? -1 : 1);
        }
      }}
    >
      <input
        aria-label="查找已加载的消息"
        placeholder="查找已加载的消息"
        onInput={(e) => {
          setIndex(0);
          setQuery(e.currentTarget.value);
        }}
      />
      <span role="status">
        {current() + 1}/{hits().length}
      </span>
      <button type="button" class="icon-btn" aria-label="上一个" disabled={!hits().length} onClick={() => move(-1)}>
        ↑
      </button>
      <button type="button" class="icon-btn" aria-label="下一个" disabled={!hits().length} onClick={() => move(1)}>
        ↓
      </button>
      <button type="button" class="icon-btn" aria-label="关闭查找" onClick={props.close}>
        ×
      </button>
    </div>
  );
}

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
      <For each={tailNotices()}>
        {(message) => (
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>
              {zhOnly(explainError(message))}
              <details class="raw">
                <summary>原始信息</summary>
                <pre>{message}</pre>
              </details>
            </div>
          </div>
        )}
      </For>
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

const PRE_TYPES = (t: string) => t.startsWith("prefetch.") || t === "tier.decision";

/**
 * 一轮的助手侧内容：预取/选档卡在上；有持久分块时按 seq 穿插“思考 → 文字 → 工具 → 文字”，
 * 否则（旧历史）沿用工具折叠行 / A turn's assistant side, interleaved by seq when durable parts exist.
 */
function QuotaText(props: { lines: string[] }) {
  return (
    <span title={TURN_QUOTA_HINT}>
      {props.lines.join(" · ")}
      <span class="sr-only">（{TURN_QUOTA_HINT}）</span>
    </span>
  );
}

function MessageTime(props: { at?: number }) {
  return (
    <Show when={showTimePref() && props.at}>
      <time
        class="msg-time"
        dateTime={new Date(props.at!).toISOString()}
        title={new Date(props.at!).toLocaleString("zh-CN")}
      >
        {formatMessageTime(props.at!)}
      </time>
    </Show>
  );
}

function TurnUsageLine(props: { usage?: TurnUsageSummary; quota?: string[]; onShowReceipt?: () => void }) {
  const view = () => props.usage && formatTurnUsage(props.usage);
  // 只按“有没有回调”决定显示；点击时再取回调，父组件每次传新函数也不重建按钮。
  // Gate on presence only and read the handler at click time, so a fresh callback identity doesn't rebuild the button.
  const hasReceipt = createMemo(() => !!props.onShowReceipt);
  const link = () => (
    <Show when={hasReceipt()}>
      <button type="button" class="btn-link usage-detail-link" onClick={() => props.onShowReceipt?.()}>
        用量明细
      </button>
    </Show>
  );
  return (
    <Show
      when={view()}
      fallback={
        <Show when={(props.quota?.length ?? 0) > 0 || hasReceipt()}>
          <div class="turn-usage">
            <span class="usage-metrics">
              <QuotaText lines={props.quota ?? []} />
            </span>
            {link()}
          </div>
        </Show>
      }
    >
      {(v) => (
        <div class={`turn-usage${v().cacheInvalidated ? " is-cache-miss" : ""}`}>
          <span class="usage-metrics">
            <span>{v().inputText}</span>
            <span class="usage-sep" aria-hidden="true">
              {" "}
              ·{" "}
            </span>
            <span class={v().cacheInvalidated ? "ac-text" : "usage-hi"}>{v().cacheText}</span>
            <span class="usage-sep" aria-hidden="true">
              {" "}
              ·{" "}
            </span>
            <span>{v().outputText}</span>
            <Show when={props.quota}>
              {(lines) => (
                <>
                  <span class="usage-sep" aria-hidden="true">
                    {" "}
                    ·{" "}
                  </span>
                  <QuotaText lines={lines()} />
                </>
              )}
            </Show>
          </span>
          {link()}
        </div>
      )}
    </Show>
  );
}

/**
 * 会话已无运行回合，或工具所在的回合已结束时，仍停在进行中的工具是被中断的；已转入后台、作业还在跑的除外。
 * With no active run, or once the tool's own run is over, a still-running tool was interrupted,
 * unless it was handed to the background and its job is still running.
 */
const settledTool = (tool: Record<string, unknown>, idle: boolean, inBackground = false) => {
  if ((tool.state ?? "running") !== "running") return tool;
  if (inBackground) return tool.background === true ? tool : { ...tool, background: true };
  return idle && tool.background !== true ? { ...tool, state: "interrupted" } : tool;
};

/** 正文之间单独的一步 / A single step between two texts. */
function ToolStep(props: { events: DurableEvent[] | undefined; settled: boolean; inBackground: boolean; now: number }) {
  const events = createQuiet(() => props.events),
    settled = createQuiet(() => props.settled),
    inBackground = createQuiet(() => props.inBackground);
  const latest = createMemo(() => toolActivity(events() ?? [])[0]);
  const tool = createMemo(() => latest() && settledTool(latest(), settled(), inBackground()));
  return (
    <Show when={tool()}>
      {(t) => (
        <div class="flow-tool">
          <ToolCard tool={t()} now={props.now} />
        </div>
      )}
    </Show>
  );
}

function WindowSwitchCard(props: { detail: string }) {
  const [open, setOpen] = createSignal(false);
  return (
    <div class="window-switch handoff-sep" role="note">
      <div class="handoff-line">
        <button type="button" class="handoff-pill" aria-expanded={open()} onClick={() => setOpen((v) => !v)}>
          <b>上下文换窗</b>
          <Show when={props.detail}>
            <span class="muted">{props.detail}</span>
          </Show>
          <span class="handoff-caret">{open() ? "收起 ▴" : "详情 ▾"}</span>
        </button>
      </div>
      <Show when={open()}>
        <div class="handoff-detail open">
          <div>
            <div class="hd-k">换窗说明</div>
            <div class="hd-v">{props.detail || "已自动折叠早期上下文并继承当前任务与结构化记忆"}</div>
          </div>
          <div>
            <div class="hd-k">历史消息</div>
            <div class="hd-v">页面完整保留可浏览，右侧上下文面板可查看当前窗口构成</div>
          </div>
        </div>
      </Show>
    </div>
  );
}

/** 步骤列表的滚动位置，跨重新挂载保留；Infinity 表示停在底部 / Step list scroll offsets kept across remounts; Infinity means pinned to the bottom. */
const flowGroupScroll = new Map<string, number>();

function ToolGroup(props: {
  foldId: string;
  items: GroupChildSegment[];
  callData: Map<string, DurableEvent[]>;
  idle: boolean;
  runEnded?: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  now: number;
  running: boolean;
  isLast: boolean;
  thinkingScroll: Map<string, number>;
  layoutOrder: readonly string[];
  reasoningFoldId: (item: Extract<GroupChildSegment, { kind: "reasoning" }>) => string;
}) {
  const foldId = () => props.foldId;
  const open = createMemo(() => isFoldOpen(foldId()));
  const [toggled, setToggled] = createSignal(false);
  // 展开后的步骤在固定高度的内部区域里滚动：停在底部时跟随新步骤，往上翻时保持位置
  // Open steps scroll inside a bounded viewport: follow new steps when pinned to the bottom, hold still otherwise.
  const bindBody = (el: HTMLDivElement) => {
    if (isServer) return;
    const atBottom = () => el.scrollHeight - el.scrollTop - el.clientHeight <= 4;
    const restore = () => {
      const saved = flowGroupScroll.get(foldId());
      if (saved === undefined || saved === Infinity) el.scrollTop = el.scrollHeight;
      else el.scrollTop = saved;
    };
    let restoring = true;
    const onScroll = () => {
      if (!restoring) flowGroupScroll.set(foldId(), atBottom() ? Infinity : el.scrollTop);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    const follow = () => {
      if (flowGroupScroll.get(foldId()) === Infinity || flowGroupScroll.get(foldId()) === undefined)
        el.scrollTop = el.scrollHeight;
    };
    const mo = new MutationObserver(follow);
    mo.observe(el, { childList: true, subtree: true, characterData: true });
    const ro = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(follow);
    ro?.observe(el);
    queueMicrotask(() => {
      restore();
      requestAnimationFrame(() => {
        restore();
        restoring = false;
      });
    });
    onCleanup(() => {
      el.removeEventListener("scroll", onScroll);
      mo.disconnect();
      ro?.disconnect();
    });
  };
  const settled = (callId: string) => props.idle || !!props.runEnded?.(callId);
  const toolFor = (callId: string) => {
    const t = toolActivity(props.callData.get(callId) ?? [])[0];
    return t ? settledTool(t, settled(callId), !!props.inBackground?.(callId)) : undefined;
  };
  const step = (callId: string) => (
    <ToolStep
      events={props.callData.get(callId)}
      settled={settled(callId)}
      inBackground={!!props.inBackground?.(callId)}
      now={props.now}
    />
  );
  const tools = createMemo(() =>
    props.items
      .filter((item): item is Extract<GroupChildSegment, { kind: "tool" }> => item.kind === "tool")
      .map(
        (item) =>
          toolFor(item.callId) ?? { call_id: item.callId, state: settled(item.callId) ? "interrupted" : "running" },
      ),
  );
  const stepCount = () => tools().length;
  const isRunning = () => tools().some((t) => (t.state ?? "running") === "running");
  const failedCount = () => tools().filter((t) => t.state === "failed").length;
  const runningAgents = () =>
    tools().filter((t) => t.name === "subagent" && (t.state ?? "running") === "running").length;
  const interactiveTools = () => tools().filter(isInteractiveTool);
  const activeTool = () => [...tools()].reverse().find((t) => (t.state ?? "running") === "running") ?? tools().at(-1);
  const timeline = createMemo(() => groupTimeline(tools(), props.now));
  const actionSummary = () => {
    const t = activeTool();
    if (!t) return "工具调用";
    return (
      cleanRationale(t.rationale) ||
      firstLine(t.command_summary) ||
      (t.name ? toolDisplayName(String(t.name)) : "工具调用")
    );
  };
  return (
    <div class="fold-wrap flow-group-wrap">
      <details
        class={`fold act flow-group${isRunning() ? " is-running" : ""}${failedCount() > 0 ? " is-failed" : ""}`}
        open={open()}
        onToggle={(e) => {
          setToggled(e.currentTarget.open);
          setFoldOpen(foldId(), e.currentTarget.open);
        }}
      >
        <summary>
          <span
            class={`act-dot is-${isRunning() ? "running" : failedCount() > 0 ? "failed" : "done"}`}
            aria-hidden="true"
          />
          <span class="chev" aria-hidden="true" />
          <span class="k">{`${stepCount()} 步`}</span>
          <span class="s">{actionSummary()}</span>
          <Show when={runningAgents() > 0}>
            <span class="t group-agents">{`${runningAgents()} 个子代理运行中`}</span>
          </Show>
          <Show when={failedCount() > 0}>
            <span class="t group-fail-badge">{`${failedCount()} 项失败`}</span>
          </Show>
          {/* 每步一个点：折叠时也能看到进度、失败和合计耗时 / One mark per step plus the total time, visible while collapsed. */}
          <span class="tl-strip" aria-hidden="true">
            <Show when={timeline().more > 0}>
              <span class="tl-more">+{timeline().more}</span>
            </Show>
            <For each={timeline().marks}>{(mark) => <i class={"tl-mark is-" + mark} />}</For>
          </span>
          <Show when={timeline().totalMs > 0}>
            <span class="t tl-total">{formatDurationMs(Math.round(timeline().totalMs))}</span>
          </Show>
        </summary>
        <Show when={isServer || toggled() || open()}>
          <div class="flow-group-body" ref={bindBody}>
            <For each={props.items}>
              {(item, idx) => (
                <Show
                  when={item.kind === "tool"}
                  fallback={
                    <Thinking
                      reasoning={(item as Extract<GroupChildSegment, { kind: "reasoning" }>).text}
                      live={props.running && props.isLast && idx() === props.items.length - 1}
                      foldId={props.reasoningFoldId(item as Extract<GroupChildSegment, { kind: "reasoning" }>)}
                      scrollPositions={props.thinkingScroll}
                      layoutOrder={props.layoutOrder}
                    />
                  }
                >
                  {step((item as Extract<GroupChildSegment, { kind: "tool" }>).callId)}
                </Show>
              )}
            </For>
          </div>
        </Show>
      </details>
      <Show when={!open() && interactiveTools().length > 0}>
        <div class="flow-group-alerts">
          <For each={interactiveTools()}>
            {(t) => (
              <div class="flow-tool">
                <ToolCard tool={t} now={props.now} />
              </div>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}

/** 回合被截断时的提示和“继续” / Notice shown under a truncated turn, with a Continue action. */
export function TruncatedNotice(props: { reason: string; onContinue?: () => void; busy?: boolean }) {
  return (
    <div class="turn-truncated" role="status">
      <Icon name="alert" size={14} />
      <span>{truncationLabel(props.reason)}</span>
      <Show when={props.onContinue}>
        {(go) => (
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.busy}
            title={`发送“${CONTINUE_TEXT}”让助手接着写，不影响输入框里的草稿`}
            onClick={() => go()()}
          >
            {CONTINUE_TEXT}
          </button>
        )}
      </Show>
    </div>
  );
}

function TurnBody(props: {
  leadingNotices?: string[];
  notices?: string[];
  truncation?: import("./truncationCore.ts").TruncationInfo | null;
  onContinue?: () => void;
  continueBusy?: boolean;
  events: DurableEvent[];
  pending?: import("./turnCore.ts").TurnFlowOptions["pending"];
  running: boolean;
  idle?: boolean;
  runEnded?: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  thinkingScroll: Map<string, number>;
  thinkingFoldId: (messageId: string) => string;
  fallbackUsage?: TurnUsageSummary;
  fallbackQuota?: string[];
  onShowReceipt?: () => void;
  onSkipPrefetch: (callId: string) => Promise<unknown>;
}) {
  const [now, setNow] = createSignal(Date.now());
  // 历史回合不需要计时，只在会话仍有运行时走表 / Settled history needs no clock; tick only while something can still run.
  createEffect(() => {
    const stop = turnClock(props.running, setNow);
    if (stop) onCleanup(stop);
  });
  const events = createLogMemo(() => props.events);
  const running = createQuiet(() => props.running);
  const pending = createMemo(() => props.pending);
  const scanTurnAux = createTurnAuxScanner(PRE_TYPES);
  const turnAux = createMemo(() => scanTurnAux(events()));
  const pre = createMemo(() => turnAux().pre);
  const parts = createMemo(() => turnAux().parts);
  const callData = () => turnAux().callData;
  const liveFoldParts = new Map<string, string>();
  const liveGroupKeys = new Map<string, string>();
  const seenOutside = new Set<string>();
  const pinnedOutside = new Set<string>();
  const reasoningKeyFor = (messageId: string, partKey: string, allKeys?: Set<string>) => {
    if (!messageId) return "part:" + partKey;
    let livePart = liveFoldParts.get(messageId);
    if (livePart === undefined || (allKeys && !allKeys.has(livePart))) {
      livePart = partKey;
      liveFoldParts.set(messageId, livePart);
    }
    const fold = props.thinkingFoldId(messageId);
    return livePart === partKey ? fold : fold + ":" + partKey;
  };
  const childFoldId = (seg: GroupChildSegment, allKeys?: Set<string>) =>
    seg.kind === "tool" ? "tool:" + seg.callId : reasoningKeyFor(seg.messageId, seg.key, allKeys);
  const flow = createMemo(() => {
    if (!parts()) return new Map<string, FlowSegment>();
    for (const fid of seenOutside) {
      if (isFoldOpen(fid)) pinnedOutside.add(fid);
    }
    const evs = events();
    const base = turnFlow(evs, { liveTail: running(), pending: pending() });
    const allKeys = new Set<string>();
    for (const seg of base) {
      if (seg.kind === "group") {
        for (const item of seg.items) allKeys.add(item.key);
      } else {
        allKeys.add(seg.key);
      }
    }
    for (const seg of base) {
      if (seg.kind === "reasoning" && seg.messageId) {
        reasoningKeyFor(seg.messageId, seg.key, allKeys);
      }
    }
    const segments =
      pinnedOutside.size === 0
        ? base
        : turnFlow(evs, {
            liveTail: running(),
            pending: pending(),
            isPinnedOutside: (seg) => pinnedOutside.has(childFoldId(seg, allKeys)),
          });
    return new Map(
      segments.map((seg) => {
        let key = "part:" + seg.key;
        if (seg.kind === "group") {
          const toolCallIds = seg.items
            .filter((item): item is Extract<GroupChildSegment, { kind: "tool" }> => item.kind === "tool")
            .map((item) => item.callId);
          key = resolveGroupFoldKey(toolCallIds, liveGroupKeys);
        } else if (seg.kind === "report") {
          key = "report:" + seg.callId;
        } else if (seg.kind === "tool") {
          const fid = "tool:" + seg.callId;
          seenOutside.add(fid);
          if (isFoldOpen(fid)) pinnedOutside.add(fid);
        } else if (seg.kind === "reasoning") {
          key = reasoningKeyFor(seg.messageId, seg.key, allKeys);
          seenOutside.add(key);
          if (isFoldOpen(key)) pinnedOutside.add(key);
        }
        return [key, seg] as const;
      }),
    );
  });
  const flowKeys = createMemo(() => [...flow().keys()], [], {
    equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]),
  });
  const rest = createMemo(() => events().filter((e) => !PRE_TYPES(e.type)));
  const blocker = createMemo(() =>
    blockerSummary(events().find((e) => e.type === "run.finished" && e.data.status === "failed")?.data.reason),
  );
  const safetyBlock = createMemo(() =>
    safetyBlockReason(events().find((e) => e.type === "run.finished" && e.data.status === "failed")?.data.reason),
  );
  const safetyNotes = createMemo(() =>
    events()
      .filter((e) => e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(e.data.code ?? "")))
      .map((e) => String(e.data.message ?? "").split(" / ")[0]),
  );
  const quotaPausedRuns = createMemo(() =>
    [
      ...new Set(
        events()
          .filter(isQuotaWrapFinish)
          .map((e) => e.run_id ?? String(e.data.run_id ?? "")),
      ),
    ].filter(Boolean),
  );
  return (
    <>
      <ToolActivity events={pre()} onSkipPrefetch={props.onSkipPrefetch} />
      <For each={props.leadingNotices ?? []}>
        {(message) => (
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>
              {zhOnly(explainError(message))}
              <details class="raw">
                <summary>原始信息</summary>
                <pre>{message}</pre>
              </details>
            </div>
          </div>
        )}
      </For>
      <Show
        when={parts()}
        fallback={
          <>
            <For each={events().filter(isWindowSwitch)}>
              {(e) => <WindowSwitchCard detail={windowSwitchDetail(e, events())} />}
            </For>
            <ToolActivity
              events={rest()}
              onSkipPrefetch={props.onSkipPrefetch}
              settle={(tool) =>
                settledTool(
                  tool,
                  !!props.idle || !!props.runEnded?.(String(tool.call_id ?? "")),
                  !!props.inBackground?.(String(tool.call_id ?? "")),
                )
              }
            />
          </>
        }
      >
        <article class="msg msg-assistant turn-flow">
          {/* 运行状态在输入框下的状态行；时间在回合末尾 / Run state lives in the status line; the time sits at the end of the turn. */}
          <span class="sr-only">助手：</span>
          <For each={flowKeys()}>
            {(id) => {
              const seg = createMemo(() => flow().get(id));
              return (
                <Show when={seg()}>
                  {(s) => (
                    <Switch
                      fallback={
                        <div class="msg-body" data-flow-part={s().key}>
                          <Markdown
                            text={(s() as { text: string }).text}
                            streaming={running() && id === flowKeys().at(-1)}
                          />
                        </div>
                      }
                    >
                      <Match when={s().kind === "tool"}>
                        <ToolStep
                          events={callData().get((s() as { callId: string }).callId)}
                          settled={!!props.idle || !!props.runEnded?.((s() as { callId: string }).callId)}
                          inBackground={!!props.inBackground?.((s() as { callId: string }).callId)}
                          now={now()}
                        />
                      </Match>
                      <Match when={s().kind === "report"}>
                        <ReportLine
                          text={(s() as { text: string }).text}
                          images={(s() as { images?: unknown[] }).images}
                        />
                      </Match>
                      <Match when={s().kind === "group"}>
                        <ToolGroup
                          foldId={id}
                          items={(s() as { items: GroupChildSegment[] }).items}
                          callData={callData()}
                          idle={!!props.idle}
                          runEnded={props.runEnded}
                          inBackground={props.inBackground}
                          now={now()}
                          running={running()}
                          isLast={id === flowKeys().at(-1)}
                          thinkingScroll={props.thinkingScroll}
                          layoutOrder={flowKeys()}
                          reasoningFoldId={(item) => {
                            if (!item.messageId) return "part:" + item.key;
                            const fold = props.thinkingFoldId(item.messageId);
                            const livePart = liveFoldParts.get(item.messageId);
                            if (livePart === undefined) {
                              liveFoldParts.set(item.messageId, item.key);
                              return fold;
                            }
                            return livePart === item.key ? fold : fold + ":" + item.key;
                          }}
                        />
                      </Match>
                      <Match when={s().kind === "window"}>
                        <WindowSwitchCard detail={(s() as { detail: string }).detail} />
                      </Match>
                      <Match when={s().kind === "reasoning"}>
                        <Thinking
                          reasoning={(s() as { text: string }).text}
                          live={running() && id === flowKeys().at(-1)}
                          foldId={id}
                          scrollPositions={props.thinkingScroll}
                          layoutOrder={flowKeys()}
                        />
                      </Match>
                    </Switch>
                  )}
                </Show>
              );
            }}
          </For>
        </article>
      </Show>
      <For each={quotaPausedRuns()}>
        {() => (
          <div class="inline-note" role="status">
            旧回合已因额度收尾
          </div>
        )}
      </For>
      <For each={props.notices ?? []}>
        {(message) => (
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>
              {zhOnly(explainError(message))}
              <details class="raw">
                <summary>原始信息</summary>
                <pre>{message}</pre>
              </details>
            </div>
          </div>
        )}
      </For>
      <For each={safetyNotes()}>
        {(note) => (
          <div class="inline-note" role="status">
            {note}
          </div>
        )}
      </For>
      <Show when={safetyBlock()}>
        {(reason) => (
          <div class="inline-note" role="status">
            模型确认拦截：{reason()}
          </div>
        )}
      </Show>
      <Show when={blocker()}>
        {(summary) => (
          <div class="inline-note" role="status">
            需要人工介入：{summary()}
          </div>
        )}
      </Show>
      <Show when={!props.running && props.truncation}>
        {(info) => <TruncatedNotice reason={info().reason} onContinue={props.onContinue} busy={props.continueBusy} />}
      </Show>
      <Show when={!props.running && (props.fallbackUsage || (props.fallbackQuota && props.fallbackQuota.length > 0))}>
        <TurnUsageLine usage={props.fallbackUsage} quota={props.fallbackQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
    </>
  );
}

function MessageItem(props: {
  footer?: boolean;
  msg: TimelineMessage;
  thinkingScroll: Map<string, number>;
  turn?: number;
  deliveryLabel?: string;
  cancelInputId?: string;
  onCancelInput?: MessageListProps["onCancelInput"];
  onRestoreWithdrawn?: MessageListProps["onRestoreWithdrawn"];
  onRestoreFailed?: MessageListProps["onRestoreFailed"];
  pinned: boolean;
  running: boolean;
  turnUsage?: TurnUsageSummary;
  turnQuota?: string[];
  onShowReceipt?: () => void;
  unsupported: (method: string) => boolean;
  onPin: (messageId: string, pinned: boolean) => void;
  onFork?: (msg: TimelineMessage) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => Promise<unknown> | void;
  onLoadReasoning?: (msg: TimelineMessage) => Promise<{ ok: boolean }>;
  onFeedback: (text: string) => void;
}) {
  const m = () => props.msg;
  const [toggled, setToggled] = createSignal(false);
  const isUser = () => m().role === "user";
  const [withdrawal, setWithdrawal] = createSignal<InputWithdrawal | "busy">();
  const withdraw = async () => {
    const cancel = props.onCancelInput,
      inputId = props.cancelInputId;
    if (
      !cancel ||
      !inputId ||
      withdrawal() === "busy" ||
      withdrawal() === "cancelled" ||
      withdrawal() === "not_pending"
    )
      return;
    setWithdrawal("busy");
    setWithdrawal(await cancel(m().session_id, inputId));
  };
  const deliveryText = () => {
    if (props.deliveryLabel === INPUT_WITHDRAWN_LABEL || withdrawal() === "cancelled") return INPUT_WITHDRAWN_LABEL;
    if (withdrawal() === "not_pending") return "已开始准备或不在待发队列，未撤回";
    if (withdrawal() === "unconfirmed") return "撤回未确认，请查看此条消息的投递状态";
    return props.deliveryLabel;
  };
  const failed = () => m().status === "failed" || m().status === "uncertain";
  const copy = async () => {
    if (m().contentDeferred) props.onFeedback("正在读取完整正文…");
    props.onFeedback(
      await copyMessageText({
        deferred: () => !!m().contentDeferred,
        text: () => m().text,
        loadFull: () => props.onLoadFull(m()),
        write: copyText,
      }),
    );
  };
  const revertReason = () =>
    props.unsupported("session.revert") ? "当前服务不支持回退" : props.running ? "回合运行中，请先停止" : "";
  const actions = (): MenuItem[] => {
    const items: MenuItem[] = [{ label: "复制", icon: "copy", onSelect: () => void copy() }];
    if (!props.unsupported("pin.toggle")) {
      items.push({
        label: props.pinned ? "取消钉住" : "钉住",
        icon: "pin",
        onSelect: () => props.onPin(m().message_id, !props.pinned),
      });
    }
    if (props.onFork && !props.unsupported("session.fork")) {
      items.push({ label: "从此节点 Fork 分支", icon: "fork", onSelect: () => props.onFork?.(m()) });
    }
    if (isUser() && props.turn) {
      items.push({
        label: "回退到此轮之前…",
        icon: "undo",
        disabled: !!revertReason(),
        hint: revertReason() || undefined,
        onSelect: () => props.onRevert(m(), props.turn!),
      });
    }
    return items;
  };

  return (
    <article
      class={`msg msg-${isUser() ? "user" : "assistant"}${failed() ? " is-failed" : ""}${props.footer ? " msg-footer" : ""}`}
      data-message-id={m().message_id}
    >
      <Show when={failed()}>
        <div class="inline-alert" role="alert">
          <Icon name="alert" size={15} />
          <div>
            {m().status === "uncertain" ? "执行结果未确认，请先核对记录，勿重复发送。" : "本轮失败："}
            {zhOnly(explainError(m().failureReason ?? ""))}
            <Show when={m().failureReason}>
              <details class="raw">
                <summary>原因</summary>
                <pre>{m().failureReason}</pre>
              </details>
            </Show>
            <Show
              when={
                props.onRestoreFailed &&
                !props.running &&
                m().status === "failed" &&
                isUser() &&
                !m().contentDeferred &&
                !m().attachments?.length &&
                m().text.trim()
              }
            >
              <button type="button" class="btn-link" onClick={() => props.onRestoreFailed?.(m())}>
                恢复到草稿后重试（不自动发送）
              </button>
            </Show>
          </div>
        </div>
      </Show>
      <Show when={m().status === "partial"}>
        <div class="inline-alert" role="alert">
          <Icon name="alert" size={15} />
          <div>
            已收到回复，但后续步骤失败：{zhOnly(explainError(m().failureReason ?? ""))}
            <details class="raw">
              <summary>原因</summary>
              <pre>{m().failureReason}</pre>
            </details>
          </div>
        </div>
      </Show>
      <Show when={m().failureReason !== "quota_paused" && (m().status === "interrupted" || m().status === "cancelled")}>
        <div class="inline-note">已中断</div>
      </Show>
      <Show when={isUser() && deliveryText()}>
        <div class="inline-note queue-cancel-row">
          <span role="status">{deliveryText()}</span>
          <Show
            when={
              props.cancelInputId &&
              props.onCancelInput &&
              withdrawal() !== "cancelled" &&
              withdrawal() !== "not_pending"
            }
          >
            <button
              type="button"
              class="btn-link queue-cancel-button"
              disabled={withdrawal() === "busy"}
              onClick={() => void withdraw()}
            >
              {withdrawal() === "busy" ? "正在撤回…" : "撤回待发消息"}
            </button>
          </Show>
          {/* Only the device that just received the exact cancellation ACK can
              offer this shortcut; durable replay alone never populates a draft. */}
          <Show when={withdrawal() === "cancelled"}>
            <Show when={props.onRestoreWithdrawn && !m().contentDeferred}>
              <button
                type="button"
                class="btn-link queue-cancel-button"
                onClick={() => props.onRestoreWithdrawn?.(m())}
              >
                恢复到草稿
              </button>
            </Show>
            <button type="button" class="btn-link queue-cancel-button" onClick={() => void copy()}>
              复制原文
            </button>
          </Show>
        </div>
      </Show>
      <Show when={m().role === "tool"}>
        <details
          class="fold act tool-result"
          open={isFoldOpen(`msg:${m().message_id}`)}
          onToggle={(e) => {
            setToggled(e.currentTarget.open);
            setFoldOpen(`msg:${m().message_id}`, e.currentTarget.open);
          }}
        >
          <summary>
            <span class="act-dot is-done" aria-hidden="true" />
            <span class="chev" aria-hidden="true" />
            <span class="k">工具结果</span>{" "}
            <span class="s">
              {m()
                .text.split(/\r?\n/)
                .find((l) => l.trim()) ?? ""}
            </span>
          </summary>
          <pre class="fold-body">{isServer || toggled() || isFoldOpen(`msg:${m().message_id}`) ? m().text : ""}</pre>
        </details>
      </Show>
      <Show
        when={!isUser() && m().role !== "tool"}
        fallback={
          <Show when={isUser()}>
            <div class="bubble">
              <span class="sr-only">你：</span>
              <Markdown text={m().text} />
              <MessageAttachments items={m().attachments} delivery={m().attachmentDelivery} />
            </div>
            <MessageTime at={m().at_ms} />
          </Show>
        }
      >
        <Show
          when={!props.footer}
          fallback={
            <Show when={!m().reasoning}>
              <Thinking
                tokens={m().rawThinkingTokens}
                backend={m().backend}
                model={m().actualModel}
                status={m().thinkingStatus ?? "unknown"}
              />
            </Show>
          }
        >
          <div class="msg-meta">
            <span class="role" classList={{ "sr-only": (m().role ?? "assistant") === "assistant" }}>
              {roleLabel(m().role)}
            </span>
            <Show when={m().actualModel}>
              <span class="muted" title="实际响应的模型">
                {m().actualModel}
              </span>
            </Show>
            <MessageTime at={m().at_ms} />
            <Show when={props.pinned}>
              <span class="ac-text">
                <Icon name="pin" size={12} /> 已钉住
              </span>
            </Show>
          </div>
          <Thinking
            reasoning={m().reasoning}
            deferred={m().reasoningDeferred}
            onLoadFull={props.onLoadReasoning ? () => props.onLoadReasoning!(m()) : undefined}
            tokens={m().rawThinkingTokens}
            backend={m().backend}
            model={m().actualModel}
            status={m().thinkingStatus}
            foldId={thinkingFoldId(m().message_id)}
            scrollPositions={props.thinkingScroll}
          />
        </Show>
        <Show when={modelMismatch(m().selectedModel, m().actualModel)}>
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>
              所选模型与实际模型不一致：{m().selectedModel} → {m().actualModel}
            </div>
          </div>
        </Show>
        <Show when={!props.footer}>
          <Show
            when={squashInfo(m())}
            fallback={
              <div class="msg-body">
                <Markdown text={m().text} />
              </div>
            }
          >
            {(info) => (
              <details
                class="fold act squash-summary"
                open={isFoldOpen(`msg:${m().message_id}`)}
                onToggle={(e) => {
                  setToggled(e.currentTarget.open);
                  setFoldOpen(`msg:${m().message_id}`, e.currentTarget.open);
                }}
              >
                <summary>
                  <span class="act-dot is-done" aria-hidden="true" />
                  <span class="chev" aria-hidden="true" />
                  <span class="k">{squashLabel(info())}</span>
                </summary>
                <pre class="fold-body">{toggled() || isFoldOpen(`msg:${m().message_id}`) ? m().text : ""}</pre>
              </details>
            )}
          </Show>
        </Show>
      </Show>
      <Show when={m().contentDeferred}>
        <button type="button" class="btn-link" onClick={() => void props.onLoadFull(m())}>
          加载完整正文
        </button>
      </Show>
      <Show when={props.turnUsage || props.turnQuota || props.onShowReceipt}>
        <TurnUsageLine usage={props.turnUsage} quota={props.turnQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
      <div class="msg-actions" hidden={m().role === "tool"}>
        <Show when={props.footer && (m().actualModel || props.pinned || (showTimePref() && m().at_ms))}>
          <span class="msg-foot-meta">
            <Show when={m().actualModel}>
              <span title="实际响应的模型">{m().actualModel}</span>
            </Show>
            <MessageTime at={m().at_ms} />
            <Show when={props.pinned}>
              <span class="ac-text">
                <Icon name="pin" size={12} /> 已钉住
              </span>
            </Show>
          </span>
        </Show>
        <div class="hover-ops" role="toolbar" aria-label="消息操作">
          {/* actions() 每次重算都是新对象；按位置复用按钮，流式输出时不再整排重建 / Reuse buttons by position so streaming does not rebuild them. */}
          <Index each={actions()}>
            {(a) => (
              <button
                type="button"
                class="op"
                disabled={a().disabled}
                title={a().hint ?? a().label}
                onClick={() => a().onSelect?.()}
              >
                <Icon name={a().icon!} size={14} />
                <span>{a().label.replace("…", "")}</span>
              </button>
            )}
          </Index>
        </div>
        <MoreMenu
          ariaLabel="消息操作"
          triggerClass="icon-btn more-btn touch-ops"
          placement={isUser() ? "bottom-end" : "bottom-start"}
          items={actions()}
        />
      </div>
    </article>
  );
}
