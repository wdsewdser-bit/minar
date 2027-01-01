import { createMemo } from "solid-js";
import { sameList } from "../../lib/sameList.ts";
import { createLogMemo } from "../../state/store.ts";
import type { DurableEvent, LiveBlock, SessionView, TimelineMessage, TurnQuotaReadings } from "../../types.ts";
import { modelMismatch } from "../providers/providerStatus.ts";
import { turnTruncation } from "../runs/truncation.ts";
import { isTurnInput, orderMessages } from "./messageOrder.ts";
import { getSessionTimelineProjection } from "./projection.ts";
import { pendingTurnTails } from "./turnFlow.ts";
import { turnQuotaByRun } from "./turnQuota.ts";

export interface TimelineSource {
  session: SessionView | null;
  live: LiveBlock[];
  showTurnQuota?: boolean;
  turnQuotaReadings?: TurnQuotaReadings;
}

const EMPTY_EVENTS: DurableEvent[] = [];
const EMPTY_MESSAGES: TimelineMessage[] = [];
const NOTABLE_STATUS = new Set(["failed", "uncertain", "partial", "interrupted", "cancelled"]);

/** A step that only called tools gets no block of its own: the tool rows of its turn show it, and the usage of the turn
 *  has its thinking. So a count of thinking tokens without a text is no content. */
function hasVisibleContent(m: TimelineMessage): boolean {
  return (
    isTurnInput(m) ||
    !!m.text.trim() ||
    !!m.reasoning ||
    !!m.reasoningDeferred ||
    !!m.contentDeferred ||
    (m.failureReason !== "quota_paused" && NOTABLE_STATUS.has(m.status ?? "")) ||
    modelMismatch(m.selectedModel, m.actualModel)
  );
}

/** The messages in the order in which they are shown, and the turn that each of them belongs to. */
function createOrder(source: TimelineSource) {
  const events = createLogMemo(() => source.session?.events ?? EMPTY_EVENTS);
  const rawMessages = createMemo(() => source.session?.messages ?? EMPTY_MESSAGES);
  const projection = createMemo(() => getSessionTimelineProjection(events()));
  const messages = createMemo(() => {
    const dismissed = projection().dismissedQuotaMessages;
    const visible = dismissed.size
      ? rawMessages().filter((m) => m.role !== "system_notification" || !dismissed.has(m.message_id))
      : rawMessages();
    return orderMessages(visible, projection().order);
  });
  const byId = createMemo(() => new Map(messages().map((m) => [m.message_id, m])));
  /** The input whose turn an assistant or tool message belongs to. */
  const owners = createMemo(() => {
    const map = new Map<string, string>();
    const { runOwners } = projection();
    const known = byId();
    let owner = "";
    for (const m of messages()) {
      if (isTurnInput(m)) owner = m.message_id;
      else {
        const input = (m.run_id ? runOwners.get(m.run_id) : undefined) ?? owner;
        if (input && known.has(input)) map.set(m.message_id, input);
      }
    }
    return map;
  });
  /** The last answer of each turn with durable parts: the parts are the text, this message only ends it. */
  const footers = createMemo(() => {
    const last = new Map<string, string>();
    const ownerOf = owners();
    const { partTurns } = projection();
    for (const m of messages()) {
      const owner = ownerOf.get(m.message_id);
      if (owner && partTurns.has(owner) && m.role === "assistant") last.set(owner, m.message_id);
    }
    return new Set(last.values());
  });
  const ids = createMemo(
    () => {
      const ownerOf = owners();
      const { partTurns } = projection();
      const ends = footers();
      return messages()
        .filter((m) => {
          const owner = ownerOf.get(m.message_id);
          return owner && partTurns.has(owner) ? ends.has(m.message_id) : hasVisibleContent(m);
        })
        .map((m) => m.message_id);
    },
    [],
    { equals: sameList },
  );
  /** What streams in without a durable part so far. */
  const live = createMemo(() => {
    const { partMessageIds } = projection();
    const shown = source.live.filter(
      (b) => !partMessageIds.has(b.message_id) && (!!b.text || !!b.reasoning || !!b.thinking_tokens),
    );
    return new Map(shown.map((b) => [b.message_id, b]));
  });
  /** The rows from top to bottom: what streams in stands before the inputs that wait. */
  const slots = createMemo(
    () => {
      const { waiting } = projection().order;
      const waits = ids().findIndex((id) => waiting.has(id));
      const end = waits < 0 ? ids().length : waits;
      const streams = [...live().keys()].filter((id) => !byId().has(id));
      return [...ids().slice(0, end), ...streams, ...ids().slice(end)];
    },
    [],
    { equals: sameList },
  );
  const pending = createMemo(() => pendingTurnTails(projection(), source.live));
  return { byId, events, footers, ids, live, messages, owners, pending, projection, slots };
}

type Order = ReturnType<typeof createOrder>;

/** Which turn runs, and what the server measured for each run. */
function createRunFacts(source: TimelineSource, { byId, events, ids, messages, projection }: Order) {
  const activeRunId = createMemo(() => source.session?.activeRunId ?? null);
  const pinnedItems = createMemo(() => source.session?.pinnedItems);
  /** The input that the running turn is shown under; unknown before its first event. */
  const runningAnchor = createMemo(() => {
    const run = activeRunId();
    return run ? projection().runningAnchorByRun.get(run) : undefined;
  });
  const lastInput = createMemo(() => {
    const queued = projection().inputDelivery;
    return messages().findLast((m) => isTurnInput(m) && !queued.has(m.message_id))?.message_id;
  });
  const isRunning = (id: string) => {
    const run = activeRunId();
    if (!run) return false;
    const anchor = runningAnchor();
    if (anchor) return anchor === id;
    const runs = projection().runIdsByUserTurn;
    return runs.get(id) === run || (runs.size === 0 && lastInput() === id);
  };
  const lastShownInput = createMemo(() => {
    const known = byId();
    return ids().findLast((id) => isTurnInput(known.get(id) ?? {}));
  });
  const lastTruncation = createMemo(() => turnTruncation(events()));
  const turnNumbers = createMemo(() => {
    const numbers = new Map<string, number>();
    for (const m of messages()) if (m.role === "user") numbers.set(m.message_id, numbers.size + 1);
    return numbers;
  });
  const pinned = createMemo(
    () => new Set((pinnedItems() ?? []).filter((p) => p.target_kind === "message").map((p) => p.target_id)),
  );
  const lastAnswers = createMemo(() => {
    const map = new Map<string, string>();
    const known = byId();
    for (const id of ids()) {
      const m = known.get(id);
      if (m?.role === "assistant" && m.run_id) map.set(m.run_id, id);
    }
    return map;
  });
  const quotas = createMemo(() =>
    source.showTurnQuota === false ? new Map<string, string[]>() : turnQuotaByRun(events(), source.turnQuotaReadings),
  );
  return {
    activeRunId,
    isRunning,
    pinned,
    turnNumbers,
    /** The turn that must stay on the page while it runs. */
    activeTurnId: () => (activeRunId() ? (runningAnchor() ?? lastInput()) : undefined),
    isLastTurn: (id: string) => lastShownInput() === id,
    /** How the last run was cut off, for the turn it belongs to when nothing follows that turn. */
    truncationOf: (id: string) => {
      const cut = lastTruncation();
      return cut && lastShownInput() === id && projection().runIdsByUserTurn.get(id) === cut.runId ? cut : null;
    },
    /** The run that this answer ends. Its usage, its quota and its receipt stand below the answer. */
    runEndedBy: (id: string) => {
      const m = byId().get(id);
      return m?.role === "assistant" && m.run_id && lastAnswers().get(m.run_id) === id ? m.run_id : undefined;
    },
    /** The run of an input that got no answer to put these numbers below. */
    runWithoutAnswer: (id: string) => {
      const run = projection().runIdsByUserTurn.get(id);
      return run && !lastAnswers().has(run) ? run : undefined;
    },
    usageOf: (run: string | undefined) => (run ? projection().turnUsages.get(run) : undefined),
    quotaOf: (run: string | undefined) => (run ? quotas().get(run) : undefined),
  };
}

/** The notices of each turn, without those that a failed message of the turn shows already. */
function createNotices({ messages, owners, projection }: Order) {
  const shownReasons = createMemo(() => {
    const map = new Map<string, Set<string>>();
    const ownerOf = owners();
    for (const m of messages()) {
      if ((m.status !== "failed" && m.status !== "uncertain" && m.status !== "partial") || !m.failureReason) continue;
      const owner = isTurnInput(m) ? m.message_id : ownerOf.get(m.message_id);
      if (!owner) continue;
      const reasons = map.get(owner) ?? new Set();
      map.set(owner, reasons.add(m.failureReason));
    }
    return map;
  });
  const unseen = (id: string, notices: string[] = []) => {
    const shown = notices.length ? shownReasons().get(id) : undefined;
    return shown ? notices.filter((notice) => !shown.has(notice)) : notices;
  };
  return {
    leadingNotices: (id: string) => unseen(id, projection().leadingNoticesByAnchor.get(id)),
    tailNotices: (id: string) => unseen(id, projection().tailNoticesByAnchor.get(id)),
    /** When the session tries again what failed in this turn. */
    nextTryMs: (id: string) => {
      const next = projection().nextTry;
      return next?.anchor === id ? next.atMs : undefined;
    },
    /** Notices of the session, and a handoff that is about to start. */
    sessionNotices: createMemo(() => {
      const { orphanNotices, pendingAutoHandoffNotice } = projection();
      return pendingAutoHandoffNotice ? [...orphanNotices, pendingAutoHandoffNotice] : orphanNotices;
    }),
  };
}

/** Everything the timeline shows, derived from the events and the messages of one session. */
export function createTimelineRows(source: TimelineSource) {
  const order = createOrder(source);
  return {
    ...order,
    ...createRunFacts(source, order),
    ...createNotices(order),
    sessionId: () => source.session?.session_id,
  };
}

export type TimelineRows = ReturnType<typeof createTimelineRows>;
