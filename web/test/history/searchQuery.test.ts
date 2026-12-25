import assert from "node:assert/strict";
import test from "node:test";
import {
  historyHitText,
  historyQuery,
  readHistoryAnchor,
  readHistoryText,
  searchSessionHistory,
} from "../../src/features/history/searchQuery.ts";
import type { HistorySearchHit } from "../../src/rpc/wire.ts";

const hit: HistorySearchHit = {
  message_id: "message-A",
  seq: "9007199254740995",
  role: "assistant",
  at_ms: 1,
  snippet: "🔍热部署验证已过",
  match_start: 2,
  match_end: 5,
  archived: true,
};

function recordingClient(responses: unknown[]) {
  const calls: Array<[string, object]> = [];
  return {
    calls,
    client: {
      async call<T>(method: string, params = {}): Promise<T> {
        calls.push([method, params]);
        return responses.shift() as T;
      },
    },
  };
}

test("history search sends a single-session literal query and preserves a cursor on an empty page", async () => {
  const page = { hits: [], next_cursor: "more", through_seq: hit.seq, skipped_messages: 2 };
  const { client, calls } = recordingClient([page, { ...page, hits: [hit], next_cursor: null }]);
  assert.equal(historyQuery(" 😀 "), undefined);
  assert.equal(historyQuery(" 😀窗 "), "😀窗");
  assert.equal(historyQuery("中".repeat(129)), undefined);
  await assert.rejects(searchSessionHistory(client, "s", "短"), /2 to 128/);
  assert.deepEqual(await searchSessionHistory(client, "s", " 热部署 "), page);
  assert.equal((await searchSessionHistory(client, "s", "热部署", "more")).hits[0], hit);
  assert.deepEqual(calls, [
    ["history.search", { session_id: "s", query: "热部署", limit: 20 }],
    ["history.search", { session_id: "s", query: "热部署", limit: 20, cursor: "more" }],
  ]);
});

test("UTF-16 offsets highlight after an emoji and malformed offsets stay plain text", () => {
  assert.deepEqual(historyHitText(hit), ["🔍", "热部署", "验证已过"]);
  assert.deepEqual(historyHitText({ ...hit, match_end: 999 }), [hit.snippet, "", ""]);
});

test("old hit reads only its exact decimal anchor and its necessary body chunk", async () => {
  const { client, calls } = recordingClient([
    {
      events: [
        {
          stream_id: "s",
          seq: hit.seq,
          type: "message.finalized",
          data: { role: "assistant", message_id: hit.message_id, text: "preview", content_deferred: true },
        },
      ],
    },
    { text: "full text", next_offset: 2 },
    { text: "结尾", next_offset: null },
  ]);
  const result = await readHistoryAnchor(client, "s", hit);
  assert.deepEqual(result, { text: "full text", next_offset: 2 });
  assert.deepEqual(await readHistoryText(client, "s", hit, result.next_offset!), { text: "结尾", next_offset: null });
  assert.deepEqual(calls, [
    [
      "session.events",
      {
        session_id: "s",
        after_seq: "9007199254740994",
        before_seq: "9007199254740996",
        limit: 1,
        bounded: true,
        timeline_v1: true,
      },
    ],
    ["message.content", { session_id: "s", message_id: hit.message_id, offset: 0, limit: 8192 }],
    ["message.content", { session_id: "s", message_id: hit.message_id, offset: 2, limit: 8192 }],
  ]);
});

test("a deleted or wrong-session hit must not load other message content", async () => {
  const { client, calls } = recordingClient([
    {
      events: [
        {
          stream_id: "other",
          seq: hit.seq,
          type: "message.finalized",
          data: { role: "assistant", message_id: hit.message_id, content_deferred: true },
        },
      ],
    },
  ]);
  await assert.rejects(
    readHistoryAnchor(client, "s", hit),
    /The message was not found, it may be deleted\. Search again\./,
  );
  assert.equal(calls.length, 1);
});

test("a human queue input can serve as a read-only history anchor", async () => {
  const { client, calls } = recordingClient([
    {
      events: [
        { stream_id: "s", seq: "7", type: "input.enqueued", data: { message_id: hit.message_id, text: "用户正文" } },
      ],
    },
  ]);
  assert.deepEqual(await readHistoryAnchor(client, "s", { ...hit, seq: "7", role: "user" }), {
    text: "用户正文",
    next_offset: null,
  });
  assert.equal(calls.length, 1);
});

import { searchHistoryBatch } from "../../src/features/history/searchQuery.ts";

test("bounded sparse-page continuation never mixes session cursors and labels read-only targets", async () => {
  const page = { hits: [], next_cursor: "more", through_seq: hit.seq, skipped_messages: 1 };
  const { client, calls } = recordingClient([
    page,
    { ...page, hits: [hit], next_cursor: null },
    { ...page, next_cursor: null },
  ]);
  const a = { session_id: "a", title: "A" },
    b = { session_id: "b", title: "B" };
  const result = await searchHistoryBatch(client, "热部署", [a, b], () => true);
  assert.equal(result?.hits[0].target.session_id, "b");
  assert.equal(result?.skipped, 3);
  assert.deepEqual(result?.remaining, []);
  assert.deepEqual(
    calls.map(([, p]) => [(p as any).session_id, (p as any).cursor]),
    [
      ["a", undefined],
      ["b", undefined],
      ["a", "more"],
    ],
  );
  const sparse = recordingClient(Array.from({ length: 10 }, (_, i) => ({ ...page, next_cursor: String(i) })));
  const first = await searchHistoryBatch(sparse.client, "热部署", [a], () => true);
  assert.equal(sparse.calls.length, 6);
  assert.deepEqual(first?.remaining, [{ ...a, cursor: "5" }]);
  assert.equal(await searchHistoryBatch(sparse.client, "热部署", [a], () => false), undefined);
  assert.equal(sparse.calls.length, 6);
});
test("non-advancing search cursor and a stale in-flight search stop immediately", async () => {
  const a = { session_id: "a", title: "a", cursor: "same" };
  const { client, calls } = recordingClient([
    { hits: [], next_cursor: "same" },
    { hits: [hit], next_cursor: "more" },
  ]);
  await assert.rejects(
    searchHistoryBatch(client, "热部署", [a], () => true),
    /The search does not get any further\. Search again\./,
  );
  const pending = searchHistoryBatch(client, "热部署", [a], () => calls.length < 2);
  assert.equal(await pending, undefined);
  assert.equal(calls.length, 2);
});
