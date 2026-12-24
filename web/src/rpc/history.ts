import { compareSeq } from "../lib/seq.ts";
import type { ProviderStatus } from "../providerCore.ts";
import type { HarnessRpcClient } from "../rpcCore.ts";
import type { DurableEvent, ModelPoolItem, SessionDirectoryItem, TierBindingInfo, WorkspaceInfo } from "../types.ts";
import { RpcError } from "./codec.ts";

export interface SessionDirectory {
  items?: SessionDirectoryItem[];
  workspaces?: WorkspaceInfo[];
  directory_gseq?: string;
}

/**
 * 目录回包是否不早于已应用的那次。几次 session.list 并发时回包可能乱序，
 * 较旧的快照不能整体覆盖工作区列表（会话条目另有逐项的新旧判断）。
 */
export function directoryReplyIsCurrent(replyGseq: string | undefined, appliedGseq: string | undefined): boolean {
  if (replyGseq === undefined || appliedGseq === undefined) return true;
  return compareSeq(replyGseq, appliedGseq) >= 0;
}

export type CatalogTargets = {
  onProviders: (providers: ProviderStatus[]) => void;
  onTiers: (tiers: TierBindingInfo[], models: ModelPoolItem[]) => void;
  onCatalogSettled?: (loaded: boolean) => void;
};

type CatalogLane = "providers" | "tiers" | "settled";
const catalogReads = new WeakMap<
  HarnessRpcClient,
  {
    next: number;
    applied: Partial<Record<CatalogLane, number>>;
  }
>();

export async function refreshProviderCatalog(client: HarnessRpcClient, targets: CatalogTargets) {
  const connection = client.initResult;
  let history = catalogReads.get(client);
  if (!history) {
    history = { next: 0, applied: {} };
    catalogReads.set(client, history);
  }
  const current = history,
    request = ++current.next;
  const apply = (lane: CatalogLane, fn: () => void) => {
    if (connection !== client.initResult || request < (current.applied[lane] ?? 0)) return;
    current.applied[lane] = request;
    fn();
  };
  const replies = await Promise.allSettled([
    client.call<{ items: ProviderStatus[] }>("provider.list", {}).then((reply) => {
      apply("providers", () => targets.onProviders(reply.items));
    }),
    client.call<{ tiers: TierBindingInfo[]; available_models: ModelPoolItem[] }>("tier.list", {}).then((reply) => {
      apply("tiers", () => targets.onTiers(reply.tiers, reply.available_models));
    }),
  ]);
  const failure = replies.find((reply) => reply.status === "rejected");
  apply("settled", () => targets.onCatalogSettled?.(!failure));
  if (failure) throw failure.reason;
}

/** 目录一次取的会话数，取服务端允许的上限。 */
export const SESSION_DIRECTORY_LIMIT = 500;

export async function bootstrapSessionSubscription(
  client: HarnessRpcClient,
  options: CatalogTargets & {
    applyDirectory: (directory: SessionDirectory) => void;
    activeSession: () => string | null;
    onError?: (err: unknown) => void;
  },
): Promise<{ count: number; listSupported: boolean }> {
  const connection = client.initResult;
  const report = (err: unknown) => {
    if (connection === client.initResult && !(err instanceof RpcError && err.isCapabilityUnsupported))
      options.onError?.(err);
  };
  const directoryRead = client
    .call<SessionDirectory>("session.list", { limit: SESSION_DIRECTORY_LIMIT })
    .catch((err) => {
      report(err);
      return undefined;
    });
  void refreshProviderCatalog(client, options).catch(report);
  const directory = await directoryRead;
  if (connection !== client.initResult) throw new Error("Connection replaced during bootstrap");
  const items = Array.isArray(directory?.items) ? directory.items : [];
  let listSupported = false;
  if (directory) {
    try {
      options.applyDirectory(directory);
      listSupported = true;
    } catch (err) {
      report(err);
    }
  }
  const active = options.activeSession();
  const selected = items.find((item) => item.session_id === active);
  const isOpen = (item: SessionDirectoryItem) => item.session_id && !item.archived && item.state !== "archived";
  const timeline = selected
    ? isOpen(selected)
      ? selected.session_id
      : null
    : (items.find(isOpen)?.session_id ?? null);
  await client.setTimelineSession(timeline);
  return { count: items.length, listSupported };
}

/** Read one older turn window at a fixed exclusive revision. It commits atomically. */
export async function readOlderTimeline(
  client: Pick<HarnessRpcClient, "call">,
  id: string,
  before: string,
  stillOpen: () => boolean,
): Promise<{ events: DurableEvent[]; earlier?: string } | undefined> {
  let after = "0";
  let earlier: string | undefined;
  let first = true;
  const events: DurableEvent[] = [];
  while (stillOpen()) {
    const page = await client.call<{
      events: DurableEvent[];
      next_cursor: string | null;
      history_before_seq?: string | null;
    }>("session.events", {
      session_id: id,
      after_seq: after,
      before_seq: before,
      bounded: true,
      timeline_v1: true,
      ...(first ? { recent: true } : {}),
    });
    if (!stillOpen()) return;
    if (first) earlier = page.history_before_seq ?? undefined;
    first = false;
    events.push(...page.events);
    if (page.next_cursor == null) return { events, earlier };
    if (compareSeq(page.next_cursor, after) <= 0 || compareSeq(page.next_cursor, before) >= 0) {
      throw new Error("Invalid history cursor");
    }
    after = page.next_cursor;
  }
}

type ContentChunk = { text: string; next_offset: number | null };

/** Reads a long text part by part. An offset that does not advance would repeat the same request forever. */
async function readChunks(read: (offset: number) => Promise<ContentChunk>): Promise<string> {
  let offset = 0;
  let text = "";
  for (;;) {
    const chunk = await read(offset);
    text += chunk.text;
    if (chunk.next_offset === null) return text;
    if (!Number.isSafeInteger(chunk.next_offset) || chunk.next_offset <= offset)
      throw new Error("Invalid content offset");
    offset = chunk.next_offset;
  }
}

export async function readToolContent(
  client: Pick<HarnessRpcClient, "call">,
  sessionId: string,
  seq: string,
): Promise<Record<string, unknown>> {
  return JSON.parse(await readChunks((offset) => client.call("tool.content", { session_id: sessionId, seq, offset })));
}

export type MessageField = "text" | "reasoning";

export function readMessageContent(
  client: Pick<HarnessRpcClient, "call">,
  sessionId: string,
  messageId: string,
  field: MessageField,
): Promise<string> {
  return readChunks((offset) =>
    client.call("message.content", {
      session_id: sessionId,
      message_id: messageId,
      offset,
      // Servers without the field only know the text.
      ...(field === "reasoning" ? { field } : {}),
    }),
  );
}

/** Read a session newest-first: the latest window arrives first, older windows are prepended afterwards. */
export async function readSessionEventsNewestFirst(
  client: Pick<HarnessRpcClient, "call">,
  id: string,
  stillOpen: () => boolean,
  options: { window?: number; olderWindow?: number; view?: "child"; onPage?: (collected: DurableEvent[]) => void } = {},
): Promise<DurableEvent[]> {
  type Page = { events: DurableEvent[]; through_seq: string; next_cursor: string | null };
  let span = BigInt(options.window ?? 500);
  const olderSpan = BigInt(options.olderWindow ?? options.window ?? 5000);
  const view = options.view ? { view: options.view } : {};
  const probe = await client.call<Page>("session.events", { session_id: id, after_seq: "0", limit: 1, bounded: true });
  if (!stillOpen()) return [];
  let upper = BigInt(probe.through_seq) + 1n;
  let collected: DurableEvent[] = [];
  while (upper > 1n && stillOpen()) {
    const lower = upper - 1n - span > 0n ? upper - 1n - span : 0n;
    const chunk: DurableEvent[] = [];
    let after = lower;
    for (;;) {
      const page = await client.call<Page>("session.events", {
        session_id: id,
        after_seq: after.toString(),
        before_seq: upper.toString(),
        limit: 500,
        bounded: true,
        ...view,
      });
      if (!stillOpen()) return collected;
      chunk.push(...page.events);
      if (!page.next_cursor) break;
      const next = BigInt(page.next_cursor);
      if (next <= after || next >= upper - 1n) break;
      after = next;
    }
    collected = [...chunk, ...collected];
    options.onPage?.(collected);
    upper = lower + 1n;
    span = olderSpan;
  }
  return collected;
}

/** Incremental read-only event fetch for a session (used by live-updating child session viewer). */
export async function readSessionEventsSince(
  client: HarnessRpcClient,
  id: string,
  afterSeq: string,
  stillOpen: () => boolean,
  options: { limit?: number; view?: "child"; onPage?: (collected: DurableEvent[]) => void } = {},
): Promise<DurableEvent[]> {
  let after = afterSeq;
  const view = options.view ? { view: options.view } : {};
  const collected: DurableEvent[] = [];
  const limit = options.limit ?? 100;
  while (stillOpen()) {
    const page = await client.call<{ events: DurableEvent[]; through_seq: string; next_cursor: string | null }>(
      "session.events",
      { session_id: id, after_seq: after, limit, bounded: true, ...view },
    );
    if (!stillOpen()) return collected;
    collected.push(...page.events);
    options.onPage?.(collected);
    if (!page.next_cursor || compareSeq(page.next_cursor, after) <= 0) {
      return collected;
    }
    after = page.next_cursor;
  }
  return collected;
}

/** Read-only history for an explicitly opened archive, independent of the live subscription cursor. */
export async function readArchivedSession(
  client: HarnessRpcClient,
  id: string,
  stillOpen: () => boolean,
  apply: (events: DurableEvent[]) => void,
): Promise<void> {
  let after = "0";
  let through: string | undefined;
  const history: DurableEvent[] = [];
  while (stillOpen()) {
    const page = await client.call<{ events: DurableEvent[]; through_seq: string; next_cursor: string | null }>(
      "session.events",
      {
        session_id: id,
        after_seq: after,
        limit: 100,
        bounded: true,
        ...(through === undefined ? {} : { before_seq: (BigInt(through) + 1n).toString() }),
      },
    );
    if (!stillOpen()) return;
    through ??= page.through_seq;
    history.push(...page.events);
    if (!page.next_cursor || compareSeq(page.next_cursor, after) <= 0 || compareSeq(page.next_cursor, through) >= 0) {
      apply(history);
      return;
    }
    after = page.next_cursor;
  }
}
