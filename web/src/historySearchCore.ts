import type { HarnessRpcClient } from "./rpcCore.ts";
import type { DurableEvent } from "./types.ts";

type HistoryClient = Pick<HarnessRpcClient, "call">;

export interface HistorySearchHit {
  message_id: string;
  seq: string;
  role: "user" | "assistant";
  at_ms: number;
  snippet: string;
  match_start: number;
  match_end: number;
  /** The message was folded by a context action; this is not the session's archive flag. */
  archived: boolean;
}

export interface HistorySearchResult {
  hits: HistorySearchHit[];
  next_cursor: string | null;
  through_seq: string;
  skipped_messages: number;
}

export function historyQuery(raw: string): string | undefined {
  const query = raw.trim();
  const size = [...query].length;
  return size >= 2 && size <= 128 ? query : undefined;
}

export function historyHitText(hit: HistorySearchHit): [string, string, string] {
  const { snippet, match_start: start, match_end: end } = hit;
  if (![start, end].every(Number.isInteger) || start < 0 || end <= start || end > snippet.length) {
    return [snippet, "", ""];
  }
  // The server returns UTF-16 offsets. Render all three parts as text, never HTML.
  return [snippet.slice(0, start), snippet.slice(start, end), snippet.slice(end)];
}

export function searchSessionHistory(
  client: HistoryClient,
  sessionId: string,
  raw: string,
  cursor?: string,
): Promise<HistorySearchResult> {
  const query = historyQuery(raw);
  if (!query) return Promise.reject(new Error("请输入 2–128 个字符"));
  return client.call<HistorySearchResult>("history.search", {
    session_id: sessionId,
    query,
    limit: 20,
    ...(cursor ? { cursor } : {}),
  });
}

export interface HistoryTextPage {
  text: string;
  next_offset: number | null;
}

export async function readHistoryText(
  client: HistoryClient,
  sessionId: string,
  hit: HistorySearchHit,
  offset: number,
): Promise<HistoryTextPage> {
  const result = await client.call<HistoryTextPage>("message.content", {
    session_id: sessionId,
    message_id: hit.message_id,
    offset,
    limit: 8192,
  });
  if (
    typeof result.text !== "string" ||
    (result.next_offset !== null && (!Number.isSafeInteger(result.next_offset) || result.next_offset <= offset))
  ) {
    throw new Error("正文分页无效");
  }
  return result;
}

export async function readHistoryAnchor(
  client: HistoryClient,
  sessionId: string,
  hit: HistorySearchHit,
): Promise<HistoryTextPage> {
  if (!/^[1-9]\d*$/.test(hit.seq)) throw new Error("历史位置无效");
  const seq = BigInt(hit.seq);
  const page = await client.call<{ events: DurableEvent[] }>("session.events", {
    session_id: sessionId,
    after_seq: (seq - 1n).toString(),
    before_seq: (seq + 1n).toString(),
    limit: 1,
    bounded: true,
    timeline_v1: true,
  });
  const found = page.events.find(
    (e) =>
      e.stream_id === sessionId &&
      e.seq === hit.seq &&
      e.data.message_id === hit.message_id &&
      ((e.type === "input.enqueued" && hit.role === "user" && (e.data.role === "user" || e.data.role == null)) ||
        (e.type === "message.finalized" && e.data.role === hit.role)),
  );
  // Do not turn a stale/deleted hit into a read of whichever message is nearby.
  if (!found) throw new Error("找不到这条历史消息，可能已被删除。请重新搜索。");
  if (typeof found.data.text !== "string" || found.data.content_deferred === true) {
    return readHistoryText(client, sessionId, hit, 0);
  }
  return { text: found.data.text, next_offset: null };
}

export interface HistoryTarget {
  session_id: string;
  title: string;
  cursor?: string;
}
export type ScopedHit = HistorySearchHit & { target: HistoryTarget };
/**
 * No global query on the server. A user-selected cross-session search walks
 * the visible directory round-robin: one request at a time, bounded per click.
 * A sparse page is not EOF. Cursors never leave their original session.
 */
export async function searchHistoryBatch(
  client: HistoryClient,
  text: string,
  targets: readonly HistoryTarget[],
  current: () => boolean,
) {
  const remaining = [...targets];
  const hits: ScopedHit[] = [];
  let skipped = 0;
  const failed: HistoryTarget[] = [];
  for (let i = 0; i < 6 && remaining.length && hits.length < 20; ++i) {
    if (!current()) return;
    const target = remaining.shift()!;
    try {
      const page = await searchSessionHistory(client, target.session_id, text, target.cursor);
      if (!current()) return;
      if (target.cursor && page.next_cursor === target.cursor) throw new Error("搜索游标没有前进，请重新搜索。");
      skipped += page.skipped_messages;
      for (const hit of page.hits) hits.push({ ...hit, target });
      if (page.next_cursor) remaining.push({ ...target, cursor: page.next_cursor });
      if (targets.length === 1 && hits.length) break;
    } catch (e) {
      if (!current()) return;
      if (targets.length === 1) throw e;
      failed.push(target);
    }
  }
  return { remaining, hits, skipped, failed };
}
