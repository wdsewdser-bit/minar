import { createEffect, createSignal, onCleanup } from "solid-js";
import { errorText } from "../../lib/errors.ts";
import { openHistoryLayer } from "../../lib/modalStack.ts";
import { visibleTimer } from "../../lib/visibility.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { readSessionEventsNewestFirst, readSessionEventsSince } from "../../rpc/history.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { AppState, SubagentItem } from "../../types.ts";
import { type ChildTab, childNearBottom, childScroller, followChildSessionEvents } from "./childScroll.ts";
import {
  buildChildSessionView,
  type ChildViewState,
  carryLoadedChildContent,
  childViewLoadFailed,
  childViewOpening,
  mergeChildEvents,
} from "./childView.ts";

/** The session of a subagent, shown in the inspector over the list. Back in the browser returns to the list. */
export function createChildSession({
  client,
  safeRpc,
  state,
  activeSubagents,
}: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  activeSubagents: () => SubagentItem[];
}) {
  const [childView, setChildView] = createSignal<ChildViewState>();
  const [childTab, setChildTab] = createSignal<ChildTab>("log");
  const [childHasNew, setChildHasNew] = createSignal(false);
  const childScrolled = () => {
    if (childTab() === "log" && childNearBottom(childScroller())) setChildHasNew(false);
  };
  const scrollChildBottom = () => {
    const el = childScroller();
    if (el) el.scrollTop = el.scrollHeight;
    setChildHasNew(false);
  };
  const switchChildTab = (tab: ChildTab) => {
    if (childTab() === tab) return;
    setChildTab(tab);
    const el = childScroller();
    if (tab === "log") scrollChildBottom();
    else if (el) el.scrollTop = 0;
  };
  const [stoppingChild, setStoppingChild] = createSignal<string>();
  let childPollTimer: (() => void) | undefined;
  let childPollGen = 0;
  const clearChildPoll = () => {
    childPollGen += 1;
    if (childPollTimer !== undefined) {
      childPollTimer();
      childPollTimer = undefined;
    }
  };
  onCleanup(clearChildPoll);
  let leaveHistory: (() => void) | undefined;
  let opener: Element | null = null;
  const closeChildSession = () => {
    if (!childView()) return;
    clearChildPoll();
    setChildView(undefined);
    leaveHistory?.();
    // The list finds its own row again. A button in the chat gets the focus back here.
    queueMicrotask(() => {
      if (document.activeElement === document.body && opener instanceof HTMLElement && opener.isConnected)
        opener.focus({ preventScroll: true });
    });
  };
  createEffect(() => {
    const parent = childView()?.parentId;
    if (parent && parent !== state().activeSessionId) closeChildSession();
  });

  const scheduleChildPoll = (id: string, gen: number) => {
    if (childPollGen !== gen || childView()?.id !== id) return;
    const current = childView();
    if (!current) return;
    // 父会话显示运行中时继续轮询：续用的新事件可能尚未写入 / Keep polling while the parent reports a (resumed) run.
    const item = activeSubagents().find((child) => child.child_id === id);
    if (item?.state !== "running" && (buildChildSessionView(current.events).finished || item?.background)) return;
    childPollTimer = visibleTimer(() => void pollChildSession(id, gen), 800, true);
  };

  async function pollChildSession(id: string, gen: number) {
    if (childPollGen !== gen || childView()?.id !== id) return;
    try {
      const current = childView();
      if (!current) return;
      const lastSeq = buildChildSessionView(current.events).lastSeq;
      const incoming = await readSessionEventsSince(
        client,
        id,
        lastSeq,
        () => childPollGen === gen && childView()?.id === id,
        { view: "child" },
      );
      if (childPollGen !== gen || childView()?.id !== id) return;
      if (incoming.length > 0) {
        followChildSessionEvents(
          () =>
            setChildView((prev) =>
              prev && prev.id === id ? { ...prev, events: mergeChildEvents(prev.events, incoming) } : prev,
            ),
          () => childPollGen === gen && childTab() === "log",
          scrollChildBottom,
          () => setChildHasNew(true),
        );
      }
      scheduleChildPoll(id, gen);
    } catch {
      if (childPollGen === gen && childView()?.id === id) {
        childPollTimer = visibleTimer(() => void pollChildSession(id, gen), 1500, true);
      }
    }
  }

  // 按需逐块加载子会话，运行中自动增量轮询 / Load child session incrementally and auto-poll while running.
  async function stopChildSession(parentId: string, id: string) {
    setStoppingChild(id);
    try {
      await safeRpc(() => client.call("session.subagent_stop", { session_id: parentId, subagent_id: id }));
    } finally {
      setStoppingChild(undefined);
    }
  }

  async function openChildSession(id: string, parentId = state().activeSessionId ?? undefined) {
    clearChildPoll();
    const gen = childPollGen;
    if (!childView()) {
      opener = document.activeElement;
      leaveHistory = openHistoryLayer(closeChildSession);
    }
    if (childView()?.id !== id) {
      setChildTab("log");
      setChildHasNew(false);
    }
    setChildView((prev) => childViewOpening(prev, id, parentId));
    try {
      // 先显示最新一段并滚到底，更早内容往上补，补时保持视口不跳 / Newest window first (scrolled to bottom); older windows prepend without moving the viewport.
      let firstPage = true;
      const events = await readSessionEventsNewestFirst(
        client,
        id,
        () => childPollGen === gen && childView()?.id === id,
        {
          view: "child",
          onPage: (collected) => {
            if (childPollGen !== gen || childView()?.id !== id) return;
            const scroller = childScroller();
            const tabAtPage = childTab();
            const fromBottom = scroller ? scroller.scrollHeight - scroller.scrollTop : 0;
            const wasFirst = firstPage;
            firstPage = false;
            // 刷新时已有的内容留着，新读到的页并进去 / On a refresh the content already shown stays and new pages merge in.
            setChildView((prev) => {
              const kept = prev?.id === id ? prev.events : [];
              return {
                id,
                parentId,
                loading: false,
                loadingMore: true,
                events: carryLoadedChildContent(kept, mergeChildEvents(kept, collected)),
              };
            });
            requestAnimationFrame(() => {
              if (childPollGen !== gen || childTab() !== tabAtPage || tabAtPage !== "log") return;
              const el = childScroller();
              if (!el) return;
              if (wasFirst) scrollChildBottom();
              else el.scrollTop = el.scrollHeight - fromBottom;
            });
          },
        },
      );
      if (childPollGen !== gen || childView()?.id !== id) return;
      setChildView((prev) => {
        const kept = prev?.id === id ? prev.events : [];
        return { id, parentId, loading: false, events: carryLoadedChildContent(kept, mergeChildEvents(kept, events)) };
      });
      scheduleChildPoll(id, gen);
    } catch (error) {
      if (childPollGen === gen && childView()?.id === id) {
        setChildView((prev) => childViewLoadFailed(prev, id, parentId, errorText(error)));
        // 已显示的部分仍然有效，继续跟进新事件 / What is shown is still valid; keep following new events.
        if ((childView()?.events.length ?? 0) > 0) scheduleChildPoll(id, gen);
      }
    }
  }
  const restartChildPoll = (id: string) => {
    clearChildPoll();
    void pollChildSession(id, childPollGen);
  };

  return {
    childView,
    setChildView,
    childTab,
    childHasNew,
    childScrolled,
    scrollChildBottom,
    switchChildTab,
    stoppingChild,
    restartChildPoll,
    closeChildSession,
    stopChildSession,
    openChildSession,
  };
}
