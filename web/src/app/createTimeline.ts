import { createEffect, createSignal, on, onCleanup } from "solid-js";
import type { HistorySearchHit } from "../features/history/searchQuery.ts";
import { followTimeline, resetTimelineFollow } from "../features/timeline/followScroll.ts";
import { revealMessage } from "../features/timeline/Messages.tsx";

/** The scrolling history: following new output, finding text in the page, and jumping to a hit of the history search. */
export function createTimeline(deps: {
  activeSessionId: () => string | null;
  view: () => "chat" | "settings";
  ready: () => boolean;
  isUnsupported: (method: string) => boolean;
  loadOlderHistory: () => void;
}) {
  const { activeSessionId, view, ready, isUnsupported } = deps;
  const [timelineContainer, setTimelineContainer] = createSignal<HTMLDivElement>();
  const [timelineContent, setTimelineContent] = createSignal<HTMLDivElement>();

  const [finding, setFinding] = createSignal(false);
  createEffect(on([activeSessionId, view], () => setFinding(false)));
  createEffect(() => {
    const container = timelineContainer(),
      content = timelineContent();
    if (!container || !content) return;
    onCleanup(
      followTimeline(container, content, {
        onUserScroll: ({ top, movingUp }) => {
          if (!finding() && movingUp && top < 96) deps.loadOlderHistory();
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
  const openFind = () => {
    setFinding(true);
    queueMicrotask(() => {
      const input = timelineContent()?.querySelector<HTMLInputElement>(".session-find input");
      input?.focus({ preventScroll: true });
      input?.select();
    });
  };

  return {
    timelineContainer,
    setTimelineContainer,
    setTimelineContent,
    finding,
    openFind,
    closeFind: () => setFinding(false),
    historySearchSession,
    historySearchAvailable,
    openHistorySearch,
    closeHistorySearch: () => setHistorySearchSession(null),
    jumpToHistoryHit,
  };
}
