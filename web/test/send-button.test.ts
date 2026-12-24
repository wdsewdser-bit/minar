import assert from "node:assert/strict";
import test from "node:test";
import { renderToString } from "solid-js/web";
import solidPlugin from "vite-plugin-solid";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  root: new URL("..", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"),
  appType: "custom",
  plugins: [solidPlugin({ ssr: true })],
  ssr: { noExternal: true },
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});

test.after(async () => {
  await vite.close();
});

const { Composer } = (await vite.ssrLoadModule("/src/Composer.tsx")) as typeof import("../src/Composer.tsx");
const { HarnessRpcClient, sendComposerDraft } = (await vite.ssrLoadModule(
  "/src/rpcCore.ts",
)) as typeof import("../src/rpcCore.ts");

test("slow receipts only confirm the submitted draft version and attachment keys", async () => {
  const { ComposerDrafts } = await import("../src/composerDraftCore.ts");
  const drafts = new ComposerDrafts();
  drafts.set("A", "first");
  const sent = drafts.capture("A", ["submitted"]);
  const visible = new Set(["submitted", "new-A", "other-B"]);
  const removed: string[] = [];
  drafts.set("A", "next message");
  drafts.set("B", "other session");
  await Promise.resolve(); // Receipt arrives with B selected.
  drafts.confirm(sent, (key) => {
    removed.push(key);
    visible.delete(key);
  });
  assert.equal(drafts.get("B"), "other session");
  assert.equal(drafts.get("A"), "next message");
  assert.deepEqual(removed, ["submitted"]);
  assert.deepEqual([...visible], ["new-A", "other-B"]);
  const unchanged = drafts.capture("A", []);
  drafts.confirm(unchanged, (key) => removed.push(key));
  assert.equal(drafts.get("A"), "");
  assert.equal(drafts.get("B"), "other session");
  drafts.set("A", "same wording");
  const beforeEdit = drafts.capture("A", []);
  drafts.set("A", "different");
  drafts.set("A", "same wording");
  drafts.confirm(beforeEdit, () => {});
  assert.equal(drafts.get("A"), "same wording");
});

test("a first-send receipt clears only the captured version after the home draft gets a session", async () => {
  const { ComposerDrafts } = await import("../src/composerDraftCore.ts");
  for (const edited of [false, true]) {
    const drafts = new ComposerDrafts();
    drafts.set(undefined, "submitted");
    const submitted = drafts.capture(undefined, []);
    if (edited) drafts.set(undefined, "new draft");
    assert.equal(drafts.moveUnassigned("new-session"), true);
    assert.equal(drafts.get(undefined), "");
    drafts.confirm({ ...submitted, session: "new-session" }, () => {});
    assert.equal(drafts.get("new-session"), edited ? "new draft" : "");
  }
});

test("Composer shows 发送中 and disables duplicate submit while sending=true", () => {
  const htmlSending = renderToString(() =>
    Composer({
      text: "hello",
      onText: () => {},
      onSubmit: () => {},
      onFocus: () => {},
      sending: true,
      sendUnsupported: false,
      running: false,
      delivery: "queue",
      onDelivery: () => {},
      stopping: false,
      stopUnsupported: false,
      onStop: () => {},
    }),
  );
  assert.match(htmlSending, /class="send-btn is-sending"/);
  assert.match(htmlSending, /aria-label="发送中"/);
  assert.match(htmlSending, />发送中</);
  assert.match(htmlSending, /disabled/);

  const htmlIdle = renderToString(() =>
    Composer({
      text: "hello",
      onText: () => {},
      onSubmit: () => {},
      onFocus: () => {},
      sending: false,
      sendUnsupported: false,
      running: false,
      delivery: "queue",
      onDelivery: () => {},
      stopping: false,
      stopUnsupported: false,
      onStop: () => {},
    }),
  );
  assert.match(htmlIdle, /class="send-btn"/);
  assert.match(htmlIdle, /aria-label="发送"/);
  assert.doesNotMatch(htmlIdle, /is-sending/);

  const htmlRetry = renderToString(() =>
    Composer({
      text: "",
      hasAttachments: true,
      attachmentsReady: false,
      retrySend: true,
      onText: () => {},
      onSubmit: () => {},
      onFocus: () => {},
      sendUnsupported: false,
      running: false,
      delivery: "queue",
      onDelivery: () => {},
      stopping: false,
      stopUnsupported: false,
      onStop: () => {},
    }),
  );
  const retryButton = htmlRetry.match(/<button[^>]*aria-label="重试确认上一条"[^>]*>/)?.[0];
  assert.ok(retryButton);
  assert.doesNotMatch(retryButton, /disabled/);
});

test("sendComposerDraft does not swallow genuine repeat sends after confirmation", async () => {
  const calls: unknown[] = [];
  const client = {
    mutate: async (method: string, params: unknown) => {
      calls.push({ method, params });
      return { seq: String(calls.length) };
    },
  } as unknown as import("../src/rpcCore.ts").HarnessRpcClient;

  let cleared = 0;
  await sendComposerDraft(client, { session_id: "s1", expected_seq: "1", text: "repeat me", delivery: "queue" }, () => {
    cleared++;
  });
  await sendComposerDraft(client, { session_id: "s1", expected_seq: "2", text: "repeat me", delivery: "queue" }, () => {
    cleared++;
  });
  assert.equal(calls.length, 2);
  assert.equal(cleared, 2);
});

test("sendComposerDraft sends distinct command.id per call even if in-flight with identical text (no silent client dedupe)", async () => {
  const sentFrames: string[] = [];
  let onOpen: (() => void) | undefined;
  let onMsg: ((ev: { data: string }) => void) | undefined;
  class FakeWs {
    readyState = 1;
    send(data: string) {
      sentFrames.push(data);
      const req = JSON.parse(data);
      if (req.method === "initialize") {
        queueMicrotask(() =>
          onMsg?.({
            data: JSON.stringify({
              jsonrpc: "2.0",
              id: req.id,
              result: {
                server_instance_id: "srv",
                protocol: { major: 1, minor: 0 },
                device: { id: "dev", scopes: ["read", "send"] },
                capabilities: { methods: ["turn.send"] },
                log_epoch: "ep",
              },
            }),
          }),
        );
      }
    }
    close() {
      this.readyState = 3;
    }
    addEventListener(type: string, fn: any) {
      if (type === "open") {
        onOpen = fn;
        queueMicrotask(() => onOpen?.());
      }
      if (type === "message") onMsg = fn;
    }
  }
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:0/rpc",
    WebSocketImpl: FakeWs as any,
    requestTimeoutMs: 30,
  });
  try {
    await client.connect();

    let cleared = 0;
    const p1 = sendComposerDraft(
      client,
      { session_id: "s1", expected_seq: "1", text: "hello", delivery: "queue" },
      () => {
        cleared++;
      },
    );
    const p2 = sendComposerDraft(
      client,
      { session_id: "s1", expected_seq: "1", text: "hello", delivery: "queue" },
      () => {
        cleared++;
      },
    );

    const turnReqs = sentFrames.map((s) => JSON.parse(s)).filter((m) => m.method === "turn.send");
    assert.equal(turnReqs.length, 2);
    assert.notEqual(turnReqs[0].params.command.id, turnReqs[1].params.command.id);

    for (const req of turnReqs) {
      onMsg?.({
        data: JSON.stringify({ jsonrpc: "2.0", id: req.id, result: { input_id: req.id, seq: "2", status: "queued" } }),
      });
    }
    await Promise.all([p1, p2]);
    assert.equal(cleared, 2);

    await assert.rejects(
      Promise.race([
        sendComposerDraft(
          client,
          { session_id: "s1", expected_seq: "2", text: "lost receipt", delivery: "queue" },
          () => {
            cleared++;
          },
          "retry-test",
          { maxMs: 80 },
        ),
        new Promise((_, reject) => setTimeout(() => reject(new Error("test guard: RPC had no deadline")), 250)),
      ]),
      { name: "RpcUnconfirmedError" },
    );
    const lost = JSON.parse(sentFrames.at(-1)!);
    onMsg?.({ data: JSON.stringify({ id: lost.id, result: { seq: "3" } }) });
    assert.equal(cleared, 2, "late reply must not clear the draft");
    const retry = sendComposerDraft(
      client,
      { session_id: "s1", expected_seq: "2", text: "lost receipt", delivery: "queue" },
      () => {
        cleared++;
      },
      "retry-test",
      { maxMs: 80 },
    );
    const retried = JSON.parse(sentFrames.at(-1)!);
    assert.notEqual(retried.id, lost.id);
    assert.equal(retried.params.command.id, lost.params.command.id);
    assert.equal(retried.params.expected_seq, lost.params.expected_seq);
    onMsg?.({ data: JSON.stringify({ id: retried.id, result: { seq: "3" } }) });
    await retry;
    assert.equal(cleared, 3);
  } finally {
    client.disconnect();
  }
  await assert.rejects(
    sendComposerDraft(
      client,
      { session_id: "s1", expected_seq: "2", text: "after disconnect", delivery: "queue" },
      () => {},
      undefined,
      { maxMs: 80 },
    ),
    /WebSocket is not open/,
  );
});
