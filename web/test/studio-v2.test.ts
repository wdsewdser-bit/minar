import assert from "node:assert/strict";
import test from "node:test";
import {
  HarnessRpcClient,
  interruptTurn,
  isTransientDisconnectError,
  sendComposerDraft,
  type WsLike,
} from "../src/rpcCore.ts";
import { FEATURE_FLAGS_META } from "../src/settingsCore.ts";
import { orderMessagesByRun } from "../src/turnCore.ts";
import type { DurableEvent, TimelineMessage } from "../src/types.ts";
import {
  extractDiffFilesFromEvents,
  fallbackAutomationsFromMakefun,
  fallbackJobsFromEvents,
  supportsRpcMethod,
} from "../src/workbenchRpc.ts";
import { createServer } from "./viteServer.ts";

class StubSocket implements WsLike {
  static instances: StubSocket[] = [];
  readonly url: string;
  readyState = 0;
  sent: Array<Record<string, unknown>> = [];
  private listeners = new Map<string, Set<(ev: unknown) => void>>();

  constructor(url: string) {
    this.url = url;
    StubSocket.instances.push(this);
  }

  addEventListener(type: string, fn: (ev: unknown) => void) {
    if (!this.listeners.has(type)) this.listeners.set(type, new Set());
    this.listeners.get(type)!.add(fn);
  }

  removeEventListener(type: string, fn: (ev: unknown) => void) {
    this.listeners.get(type)?.delete(fn);
  }

  send(payload: string) {
    this.sent.push(JSON.parse(payload));
  }

  close() {
    this.readyState = 3;
    this.emit("close", { code: 1000, reason: "" });
  }

  open() {
    this.readyState = 1;
    this.emit("open", {});
  }

  receiveJson(obj: unknown) {
    this.emit("message", { data: JSON.stringify(obj) });
  }

  private emit(type: string, ev: unknown) {
    for (const fn of this.listeners.get(type) ?? []) fn(ev);
  }
}

function makeEvent(
  gseq: string,
  seq: string,
  type: string,
  data: Record<string, unknown>,
  runId?: string,
): DurableEvent {
  return {
    event_id: `evt-${gseq}`,
    stream_id: "s1",
    seq,
    gseq,
    type,
    event_version: 1,
    at_ms: 1_794_614_400_000,
    ...(runId ? { run_id: runId } : {}),
    data,
  };
}

test("sendComposerDraft retries transient WebSocket disconnect keeping the exact same commandId", async () => {
  const seenIds: string[] = [];
  let calls = 0;
  const fakeClient = {
    isManuallyDisconnected: false,
    mutate: async (_method: string, _params: Record<string, unknown>, opts?: { commandId?: string }) => {
      calls++;
      if (opts?.commandId) seenIds.push(opts.commandId);
      if (calls < 3) throw new Error("WebSocket is not open");
      return { ok: true };
    },
  } as unknown as HarnessRpcClient;

  let cleared = false;
  let waited = 0;
  const ok = await sendComposerDraft(
    fakeClient,
    { session_id: "s1", expected_seq: "1", text: "hello studio v2", delivery: "queue" },
    () => {
      cleared = true;
    },
    "cmd-fixed-id",
    {
      maxMs: 10_000,
      sleep: async () => {},
      onWaiting: () => {
        waited++;
      },
    },
  );
  assert.equal(ok, true);
  assert.equal(cleared, true);
  assert.equal(calls, 3);
  assert.equal(waited, 2);
  assert.deepEqual(seenIds, ["cmd-fixed-id", "cmd-fixed-id", "cmd-fixed-id"]);
  assert.equal(isTransientDisconnectError(new Error("WebSocket is not open")), true);
  assert.equal(isTransientDisconnectError(new Error("invalid params")), false);
});

test("sendComposerDraft does NOT retry WebSocket disconnect after manual disconnect()", async () => {
  let calls = 0;
  const fakeClient = {
    isManuallyDisconnected: true,
    mutate: async () => {
      calls++;
      throw new Error("WebSocket is not open");
    },
  } as unknown as HarnessRpcClient;

  await assert.rejects(
    () =>
      sendComposerDraft(
        fakeClient,
        { session_id: "s1", expected_seq: "1", text: "bye", delivery: "queue" },
        () => {},
        "cmd-manual-disc",
        { maxMs: 5000, sleep: async () => {} },
      ),
    /WebSocket is not open/,
  );
  assert.equal(calls, 1);
});

test("interruptTurn reuses the exact same command.id across 503 draining retries", async () => {
  const seenCommandIds: string[] = [];
  let attempt = 0;
  const fakeFetch = (async (_url: string | URL | Request, init?: RequestInit) => {
    attempt++;
    const body = JSON.parse(String(init?.body ?? "{}")) as { command?: { id?: string } };
    if (body.command?.id) seenCommandIds.push(body.command.id);
    if (attempt < 3) {
      return new Response(JSON.stringify({ code: -32006, message: "hot_deploy_draining" }), { status: 503 });
    }
    return new Response(JSON.stringify({ status: "requested" }), { status: 200 });
  }) as typeof fetch;

  const res = await interruptTurn("s1", "r1", "csrf-tok", fakeFetch);
  assert.equal(res.status, "requested");
  assert.equal(seenCommandIds.length, 3);
  assert.equal(new Set(seenCommandIds).size, 1, "all draining retries must share one command.id");
});

test("stream.delta forward rev gap triggers timeline resync (event.subscribe) on live connection", async () => {
  StubSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:0/ws",
    WebSocketImpl: StubSocket as unknown as typeof WebSocket,
  });
  try {
    const connectPromise = client.connect();
    const ws = StubSocket.instances[0];
    assert.ok(ws);
    ws.open();
    const initReq = ws.sent.find((m) => m.method === "initialize");
    assert.ok(initReq);
    ws.receiveJson({
      jsonrpc: "2.0",
      id: initReq.id,
      result: {
        protocol: { major: 1, minor: 0 },
        server: { name: "harness", version: "0.2.4" },
        log_epoch: "ep-1",
        capabilities: { live_block_delta_v1: true, methods: ["event.subscribe", "turn.send"] },
        device: { id: "d1", scopes: ["read", "send"] },
      },
    });
    await connectPromise;

    const syncPromise = client.setTimelineSession("s1");
    await new Promise((r) => setTimeout(r, 0));
    const subReq = ws.sent.find((m) => m.method === "event.subscribe");
    assert.ok(subReq);
    ws.receiveJson({
      jsonrpc: "2.0",
      id: subReq.id,
      result: { subscription_key: "sub-1", cut_gseq: "10", log_epoch: "ep-1", mode: "baseline" },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "subscription.snapshot",
      params: {
        subscription_key: "sub-1",
        cut_gseq: "10",
        chunk_index: "0",
        complete: true,
        timeline: [],
        live_blocks: [],
      },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "subscription.synced",
      params: { subscription_key: "sub-1", gseq: "10", log_epoch: "ep-1" },
    });
    await syncPromise;

    const sentBefore = ws.sent.filter((m) => m.method === "event.subscribe").length;

    // Seed rev "1" via stream.snapshot, then jump forward to base_rev "5" -> must trigger rebaseline event.subscribe!
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "stream.snapshot",
      params: { session_id: "s1", message_id: "m1", rev: "1", text: "hi", role: "assistant" },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "stream.delta",
      params: { session_id: "s1", message_id: "m1", rev: "6", base_rev: "5", text: { append: "gap" } },
    });
    await new Promise((r) => setTimeout(r, 15));
    const sentAfter = ws.sent.filter((m) => m.method === "event.subscribe").length;
    assert.equal(sentAfter, sentBefore + 1, "forward base_rev gap should rebaseline via event.subscribe");
  } finally {
    client.disconnect();
  }
});

test("createAppStore fine-grained streaming: 50 stream.delta updates cause 0 sidebar session partition recomputations", async () => {
  const vite = await createServer({
    configFile: false,
    root: new URL("..", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"),
    appType: "custom",
    resolve: { conditions: ["browser", "development"] },
    ssr: {
      noExternal: true,
      resolve: { conditions: ["browser", "development"], externalConditions: ["browser", "development"] },
    },
    optimizeDeps: { noDiscovery: true },
    server: { middlewareMode: true, ws: false, watch: null },
  });
  try {
    const solid = (await vite.ssrLoadModule("solid-js")) as typeof import("solid-js");
    const stateMod = (await vite.ssrLoadModule("/src/state.tsx")) as typeof import("../src/state.tsx");
    solid.createRoot((dispose) => {
      try {
        const { state, dispatch } = stateMod.createAppStore();
        // Populate 120 sessions to simulate real sidebar workload.
        const items = Array.from({ length: 120 }, (_, i) => ({
          session_id: `s-${i}`,
          title: `Session ${i}`,
          last_activity_at_ms: 1_700_000_000_000 + i * 1000,
          archived: false,
        }));
        dispatch({ type: "session.directory_synced", items });
        dispatch({ type: "session.select", sessionId: "s-0" });

        let sidebarComputes = 0;
        const sidebarParts = solid.createMemo(() => {
          sidebarComputes++;
          return stateMod.partitionSessions(state().sessions);
        });
        assert.equal(sidebarParts().active.length, 120);
        const before = sidebarComputes;

        let liveComputes = 0;
        const activeLiveText = solid.createMemo(() => {
          liveComputes++;
          return state().sessions["s-0"]?.liveBlocks["m-live"]?.text ?? "";
        });
        assert.equal(activeLiveText(), "");

        // Stream 50 incremental deltas into s-0.
        for (let i = 1; i <= 50; i++) {
          dispatch({
            type: "stream.delta",
            delta: { session_id: "s-0", message_id: "m-live", rev: String(i), delta: `tok${i} ` },
          });
        }
        assert.equal(activeLiveText().includes("tok50"), true);
        assert.equal(sidebarParts().active.length, 120);
        assert.equal(sidebarComputes, before, "streaming deltas must NOT recompute sidebar session partitions");
        assert.ok(liveComputes >= 2, "active streaming block memo must react to deltas");
      } finally {
        dispose();
      }
    });
  } finally {
    await vite.close();
  }
});

test("orderMessagesByRun scales linearly and moves late-finalized messages before the next turn input", () => {
  const N = 1500;
  const events: DurableEvent[] = [];
  const messages: TimelineMessage[] = [];
  const inputRuns = new Map<string, string>();
  let seq = 1;
  for (let i = 0; i < N; i++) {
    const runId = `r-${i}`;
    const uSeq = String(seq++);
    const startSeq = String(seq++);
    events.push(makeEvent(uSeq, uSeq, "input.enqueued", { input_id: `u-${i}`, role: "user", text: `ask ${i}` }));
    events.push(makeEvent(startSeq, startSeq, "run.started", { run_id: runId }, runId));
    inputRuns.set(`u-${i}`, runId);
    messages.push({
      session_id: "s1",
      message_id: `u-${i}`,
      role: "user",
      text: `ask ${i}`,
      finalized: true,
      seq: uSeq,
    });
    // Every other turn, place the previous turn's assistant message LATE (after the next user turn).
    if (i > 0) {
      messages.push({
        session_id: "s1",
        message_id: `a-${i - 1}`,
        run_id: `r-${i - 1}`,
        role: "assistant",
        text: `ans ${i - 1}`,
        finalized: true,
        seq: String(seq++),
      });
    }
  }
  messages.push({
    session_id: "s1",
    message_id: `a-${N - 1}`,
    run_id: `r-${N - 1}`,
    role: "assistant",
    text: `ans ${N - 1}`,
    finalized: true,
    seq: String(seq++),
  });

  const t0 = performance.now();
  const ordered = orderMessagesByRun(messages, events, inputRuns);
  const dt = performance.now() - t0;
  assert.equal(ordered.length, N * 2);
  assert.equal(ordered[0].message_id, "u-0");
  assert.equal(ordered[1].message_id, "a-0");
  assert.equal(ordered[2].message_id, "u-1");
  assert.equal(ordered[3].message_id, "a-1");
  assert.equal(ordered[ordered.length - 2].message_id, `u-${N - 1}`);
  assert.equal(ordered[ordered.length - 1].message_id, `a-${N - 1}`);
  assert.ok(dt < 500, `orderMessagesByRun on ${N * 2} messages should be linear & fast, took ${dt.toFixed(1)}ms`);
});

test("workbenchRpc capability checks and local fallback projections work cleanly", () => {
  assert.equal(supportsRpcMethod(["session.fork", "job.list"], {}, "session.fork"), true);
  assert.equal(supportsRpcMethod(["session.fork"], { "session.fork": true }, "session.fork"), false);
  assert.equal(supportsRpcMethod(["job.list"], {}, "session.fork"), false);

  const events: DurableEvent[] = [
    makeEvent("1", "1", "tool.state", {
      state: "completed",
      name: "edit",
      arguments: {
        path: "web/src/App.tsx",
        old_string: "const a = 1;",
        new_string: "const a = 2;\nconst b = 3;",
        start_line: 10,
      },
    }),
    makeEvent("2", "2", "file.changed", {
      path_display: "crates/cli/src/client/rpc.rs",
      after_blake3: "8f3c91a4deadbeef",
      diff: "@@ -10,2 +10,3 @@\n fn foo() {\n-  old();\n+  new1();\n+  new2();\n }",
    }),
    makeEvent("3", "3", "job.changed", {
      background: true,
      job_id: "job-1",
      kind: "shell",
      state: "running",
      command_summary: "cargo test",
    }),
  ];

  const diffs = extractDiffFilesFromEvents(events);
  assert.equal(diffs.length, 2);
  assert.equal(diffs[0].path, "web/src/App.tsx");
  assert.equal(diffs[0].add, 2);
  assert.equal(diffs[0].del, 1);
  assert.equal(diffs[1].path, "crates/cli/src/client/rpc.rs");
  assert.equal(diffs[1].rev, "8f3c91a4");
  assert.equal(diffs[1].add, 2);
  assert.equal(diffs[1].del, 1);

  const jobs = fallbackJobsFromEvents(events);
  assert.equal(jobs.length, 1);
  assert.equal(jobs[0].job_id, "job-1");
  assert.equal(jobs[0].state, "running");

  const autos = fallbackAutomationsFromMakefun({ enabled: true, limit: 3, root: "C:/repo" });
  assert.equal(autos.length, 1);
  assert.equal(autos[0].template, "auto_makefun");
  assert.equal(autos[0].enabled, true);
  assert.equal(autos[0].concurrency_limit, 3);
});

test("extractDiffFilesFromEvents parses live file.change and run_code applied_changes without double counting", () => {
  const events: DurableEvent[] = [
    makeEvent("1", "1", "file.change", {
      phase: "planned",
      change_id: "chg-1",
      path_key: "repo/src/sky.wgsl",
    }),
    makeEvent("2", "2", "file.change", {
      phase: "applied",
      change_id: "chg-1",
      path_key: "repo/src/sky.wgsl",
      before_blake3: null,
      after_blake3: "a53dd0c19c6ccb9d59ad5dd6babbd3d0",
    }),
    makeEvent("3", "3", "tool.state", {
      name: "run_code",
      state: "completed",
      display: {
        body: JSON.stringify({
          applied_changes: [
            {
              change_id: "chg-1",
              path: "src/sky.wgsl",
              operation: "create",
              after_rev_short: "a53dd0c1",
              unified_diff: "--- a/src/sky.wgsl\n+++ b/src/sky.wgsl\n@@ -0,0 +1,2 @@\n+line1\n+line2",
            },
            {
              change_id: "chg-2",
              path: "src/main.ts",
              operation: "replace",
              after_rev_short: "beef1234",
              unified_diff: "@@ -4,2 +4,2 @@\n-old();\n+new();",
            },
          ],
        }),
      },
    }),
  ];
  const diffs = extractDiffFilesFromEvents(events);
  assert.equal(diffs.length, 2);
  assert.equal(diffs[0].path, "src/sky.wgsl");
  assert.equal(diffs[0].status, "added");
  assert.equal(diffs[0].rev, "a53dd0c1");
  assert.equal(diffs[0].add, 2);
  assert.equal(diffs[0].del, 0);
  assert.equal(diffs[1].path, "src/main.ts");
  assert.equal(diffs[1].rev, "beef1234");
  assert.equal(diffs[1].add, 1);
  assert.equal(diffs[1].del, 1);
});

test("FEATURE_FLAGS_META exposes enable_subagents", () => {
  assert.ok(
    FEATURE_FLAGS_META.some((f) => f.key === "enable_subagents"),
    "enable_subagents must be exposed in FEATURE_FLAGS_META",
  );
});
