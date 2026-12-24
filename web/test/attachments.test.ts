import assert from "node:assert/strict";
import { test } from "node:test";
import { attachmentUrl, fileError, visionNotice } from "../src/attachmentsCore.ts";
import { sendComposerDraft } from "../src/rpcCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";

test("image-only send references uploaded IDs, never base64", async () => {
  let called: any;
  let cleared = false;
  const client = {
    mutate: async (method: string, params: any) => {
      called = { method, params };
    },
  } as any;
  assert.equal(
    await sendComposerDraft(
      client,
      { session_id: "s", expected_seq: "0", text: " ", delivery: "queue", attachments: ["att_a"] },
      () => {
        cleared = true;
      },
    ),
    true,
  );
  assert.equal(called.method, "turn.send");
  assert.deepEqual(called.params.content, []);
  assert.deepEqual(called.params.attachments, ["att_a"]);
  assert.equal(cleared, true);
});
test("unsupported vision blocks before send; AGY warns only when gateway is off", () => {
  assert.match(visionNotice("deepseek", "deepseek-flash", false)!, /不支持看图/);
  assert.match(visionNotice("agy", "gemini", true)!, /图片未送达/);
  assert.match(visionNotice("agy", "gemini-4-neon", true, false)!, /图片未送达/);
  assert.equal(visionNotice("agy", "gemini-4-neon", true, true), undefined);
  assert.match(visionNotice("agy", "gemini-4-neon", false, true)!, /不支持看图/);
  assert.equal(visionNotice("claude-bridge", "claude-haiku-5-5", true), undefined);
});
test("limits and unsupported image formats are actionable", () => {
  assert.match(fileError({ size: 6 * 1024 * 1024, type: "image/png", name: "a.png" })!, /5 MiB/);
  assert.match(fileError({ size: 1, type: "image/svg+xml", name: "a.svg" })!, /仅支持/);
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
    sendComposerDraft(
      client,
      { session_id: "s", expected_seq: "0", text: "test", delivery: "queue", attachments: ["att_a"] },
      () => {
        cleared = true;
      },
    ),
  );
  assert.equal(cleared, false);
});

test("full disk and specific upload errors are reported clearly", async () => {
  const { uploadError } = await import("../src/attachmentsCore.ts");
  assert.match(uploadError(500, '{"error":{"code":-1,"message":"STORAGE_FULL"}}'), /磁盘空间不足/);
  assert.match(uploadError(400, '{"error":{"code":-32602,"message":"ATTACHMENT_QUOTA_EXCEEDED"}}'), /配额上限/);
  assert.match(uploadError(400, '{"error":{"code":-32602,"message":"IMAGE_TOO_LARGE"}}'), /5 MiB/);
  assert.match(
    uploadError(400, '{"error":{"code":-32602,"message":"UNSUPPORTED_IMAGE_FORMAT"}}'),
    /PNG\/JPEG\/GIF\/WebP/,
  );
  assert.match(uploadError(500, "<html>"), /上传失败（500）/);
});

test("turn.send retries DRAINING with the same command id, then succeeds", async () => {
  const { RpcError } = await import("../src/rpcCore.ts");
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
      { session_id: "s", expected_seq: "0", text: "x", delivery: "queue" },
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
  const { RpcError } = await import("../src/rpcCore.ts");
  let cleared = false;
  const client = {
    mutate: async () => {
      throw new RpcError(-32006, "HOT_DEPLOY_DRAINING", "turn.send");
    },
  } as any;
  await assert.rejects(
    sendComposerDraft(
      client,
      { session_id: "s", expected_seq: "0", text: "x", delivery: "queue" },
      () => {
        cleared = true;
      },
      "c",
      { maxMs: 3000, sleep: async () => {} },
    ),
  );
  assert.equal(cleared, false);
});
