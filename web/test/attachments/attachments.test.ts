import assert from "node:assert/strict";
import { test } from "node:test";
import { attachmentUrl, fileError, visionNotice } from "../../src/features/attachments/attachments.ts";
import { sendComposerDraft } from "../../src/rpc/turn.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

test("image-only send references uploaded IDs, never base64", async () => {
  let called: any;
  let cleared = false;
  const client = {
    mutate: async (method: string, params: any) => {
      called = { method, params };
    },
  } as any;
  assert.equal(
    await sendComposerDraft(client, { session_id: "s", text: " ", delivery: "queue", attachments: ["att_a"] }, () => {
      cleared = true;
    }),
    true,
  );
  assert.equal(called.method, "turn.send");
  assert.deepEqual(called.params.content, []);
  assert.deepEqual(called.params.attachments, ["att_a"]);
  assert.equal(cleared, true);
});

test("unsupported vision blocks before send; AGY warns only when gateway is off", () => {
  assert.match(
    visionNotice("deepseek", "deepseek-flash", false)!,
    /This model cannot see pictures\. Choose one that can, then send again/,
  );
  assert.match(visionNotice("agy", "gemini", true)!, /Picture not delivered/);
  assert.match(visionNotice("agy", "gemini-4-neon", true, false)!, /Picture not delivered/);
  assert.equal(visionNotice("agy", "gemini-4-neon", true, true), undefined);
  assert.match(
    visionNotice("agy", "gemini-4-neon", false, true)!,
    /This model cannot see pictures\. Choose one that can, then send again/,
  );
  assert.equal(visionNotice("claude-bridge", "claude-haiku-5-5", true), undefined);
});

test("limits and unsupported image formats are actionable", () => {
  assert.match(fileError({ size: 6 * 1024 * 1024, type: "image/png", name: "a.png" })!, /5 MiB/);
  assert.match(
    fileError({ size: 1, type: "image/svg+xml", name: "a.svg" })!,
    /Pictures must be PNG, JPEG, GIF or WebP/,
  );
  assert.match(fileError({ size: 21 * 1024 * 1024, type: "application/pdf", name: "a.pdf" })!, /20 MiB/);
  assert.equal(fileError({ size: 1, type: "text/plain", name: "a.txt" }), undefined);
  assert.equal(
    attachmentUrl({
      id: "att_a",
      session_id: "s",
      name: "x",
      blob: { blake3: "", bytes: 1, media_type: "text/plain" },
    }),
    "/api/sessions/s/attachments/att_a",
  );
});

test("AGY skipped badge and attachment preview survive revert/reactivation and replay", () => {
  const a = {
    id: "att_a",
    session_id: "s",
    name: "p.png",
    blob: { blake3: "hash", bytes: 1, media_type: "image/png" },
  };
  const events: any[] = [
    {
      event_id: "1",
      gseq: "1",
      seq: "1",
      stream_id: "s",
      type: "input.enqueued",
      at_ms: 1,
      data: { message_id: "u", text: "", attachments: [a], attachment_delivery: "skipped" },
    },
    {
      event_id: "2",
      gseq: "2",
      seq: "2",
      stream_id: "s",
      type: "context.activated",
      at_ms: 2,
      data: { active_message_ids: [] },
    },
    {
      event_id: "3",
      gseq: "3",
      seq: "3",
      stream_id: "s",
      type: "context.activated",
      at_ms: 3,
      data: { active_message_ids: ["u"] },
    },
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  assert.deepEqual(state.sessions.s.messages[0].attachments, [a]);
  assert.equal(state.sessions.s.messages[0].attachmentDelivery, "skipped");
  assert.equal(state.sessions.s.messages[0].role, "user");
});

test("failed send preserves attachments and text for retry", async () => {
  let cleared = false;
  const client = {
    mutate: async () => {
      throw Error("offline");
    },
  } as any;
  await assert.rejects(
    sendComposerDraft(client, { session_id: "s", text: "test", delivery: "queue", attachments: ["att_a"] }, () => {
      cleared = true;
    }),
  );
  assert.equal(cleared, false);
});

test("full disk and specific upload errors are reported clearly", async () => {
  const { uploadError } = await import("../../src/features/attachments/attachments.ts");
  assert.match(
    uploadError(500, '{"error":{"code":-1,"message":"STORAGE_FULL"}}'),
    /The disk of the server is nearly full: at least 1 GB must stay free on the data drive\. Free some space, then try again/,
  );
  assert.match(
    uploadError(400, '{"error":{"code":-32602,"message":"ATTACHMENT_QUOTA_EXCEEDED"}}'),
    /This session has reached its limit for attachments \(200 files or 200 MiB\)\. Start a new session to send more/,
  );
  assert.match(uploadError(400, '{"error":{"code":-32602,"message":"IMAGE_TOO_LARGE"}}'), /5 MiB/);
  assert.match(
    uploadError(400, '{"error":{"code":-32602,"message":"UNSUPPORTED_IMAGE_FORMAT"}}'),
    /PNG, JPEG, GIF and WebP/,
  );
  assert.match(uploadError(500, "<html>"), /Not uploaded \(500\)/);
});

test("turn.send retries DRAINING with the same command id, then succeeds", async () => {
  const { RpcError } = await import("../../src/rpc/codec.ts");
  const ids: string[] = [];
  let n = 0,
    waits = 0,
    cleared = false;
  const client = {
    mutate: async (_m: string, _p: any, o: any) => {
      ids.push(o.commandId);
      if (++n < 3) throw new RpcError(-32006, "HOT_DEPLOY_DRAINING", "turn.send");
    },
  } as any;
  assert.equal(
    await sendComposerDraft(
      client,
      { session_id: "s", text: "x", delivery: "queue" },
      () => {
        cleared = true;
      },
      "cmd-1",
      {
        sleep: async () => {},
        onWaiting: () => {
          waits++;
        },
      },
    ),
    true,
  );
  assert.deepEqual(ids, ["cmd-1", "cmd-1", "cmd-1"]);
  assert.equal(waits, 2);
  assert.equal(cleared, true);
});

test("turn.send gives up after the retry budget and keeps the draft", async () => {
  const { RpcError } = await import("../../src/rpc/codec.ts");
  let cleared = false;
  const client = {
    mutate: async () => {
      throw new RpcError(-32006, "HOT_DEPLOY_DRAINING", "turn.send");
    },
  } as any;
  await assert.rejects(
    sendComposerDraft(
      client,
      { session_id: "s", text: "x", delivery: "queue" },
      () => {
        cleared = true;
      },
      "c",
      { maxMs: 3000, sleep: async () => {} },
    ),
  );
  assert.equal(cleared, false);
});

test("files picked before a session exists are uploaded with the first message", async () => {
  const { createAttachmentDrafts } = await load("/src/features/attachments/createAttachmentDrafts.ts");
  const opened: string[] = [];
  class FakeXhr {
    status = 200;
    responseText = "";
    withCredentials = false;
    upload: { onprogress?: unknown } = {};
    onload?: () => void;
    onerror?: () => void;
    onabort?: () => void;
    url = "";
    open(_method: string, url: string) {
      this.url = url;
      opened.push(url);
    }
    setRequestHeader() {}
    abort() {}
    send(file: File) {
      this.responseText = JSON.stringify({
        id: "att-" + file.name,
        session_id: "s-new",
        name: file.name,
        blob: { blake3: "x", bytes: 1, media_type: "text/plain" },
      });
      queueMicrotask(() => this.onload?.());
    }
  }
  const original = (globalThis as Record<string, unknown>).XMLHttpRequest;
  (globalThis as Record<string, unknown>).XMLHttpRequest = FakeXhr;
  try {
    let sid: string | undefined;
    const notices: string[] = [];
    const drafts = createAttachmentDrafts(
      () => sid,
      () => "csrf",
      (n: string) => notices.push(n),
    );
    drafts.add([new File(["a"], "plan.txt", { type: "text/plain" })]);
    assert.deepEqual(notices, [], "no longer asks to create a session first");
    assert.equal(drafts.items().length, 1);
    assert.equal(drafts.items()[0].status, "staged");
    assert.equal(drafts.ready(), true, "staged files do not block the first send");
    assert.equal(opened.length, 0, "nothing uploads without a session");
    sid = "s-new";
    const ids = await drafts.adopt("s-new");
    assert.deepEqual(ids, ["att-plan.txt"]);
    assert.equal(opened.length, 1);
    assert.match(opened[0], /\/api\/sessions\/s-new\/attachments\/upload\/plan\.txt$/);
    assert.equal(drafts.items()[0].status, "ready");
  } finally {
    (globalThis as Record<string, unknown>).XMLHttpRequest = original;
  }
});
