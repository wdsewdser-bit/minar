import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { HarnessRpcClient, type RpcNotification } from "../../src/rpc/client.ts";
import type { DurableEvent, LiveBlock } from "../../src/types.ts";
import { freePort } from "../helpers/freePort.ts";
import {
  createAuthWebSocketImpl,
  HARNESS_BIN,
  REPO_ROOT,
  removeDirWithRetry,
  STEP_MS,
  sleep,
  startMockProvider,
  stopChild,
  waitForServerReady,
} from "../helpers/serve.ts";

test("a real server streams a turn, and a client that comes back resumes it", async (t) => {
  assert.ok(typeof globalThis.WebSocket === "function", "Node 22+ global WebSocket is required");
  assert.ok(
    fs.existsSync(HARNESS_BIN),
    `harness binary not found at ${HARNESS_BIN}; run cargo build -p harness-cli first`,
  );

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "harness-e2e-"));
  const authDir = path.join(tmpRoot, "auth");
  const dataDir = path.join(tmpRoot, "data");
  const configPath = path.join(tmpRoot, "config.json");
  fs.mkdirSync(authDir, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });

  const provider = await startMockProvider();
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;

  const configJson = {
    schema_version: 17,
    providers: [
      {
        id: "mock-openai",
        kind: "chat_completions",
        base_url: provider.url,
        api_key_env: "HARNESS_E2E_MOCK_KEY",
        models: ["mock-model"],
      },
    ],
    tiers: {
      low: {
        primary: {
          provider_id: "mock-openai",
          model_id: "mock-model",
          default_thinking: "off",
        },
      },
      med: {
        primary: {
          provider_id: "mock-openai",
          model_id: "mock-model",
          default_thinking: "medium",
        },
      },
      high: {
        primary: {
          provider_id: "mock-openai",
          model_id: "mock-model",
          default_thinking: "high",
        },
      },
      xhigh: {
        primary: {
          provider_id: "mock-openai",
          model_id: "mock-model",
          default_thinking: "xhigh",
        },
      },
    },
  };
  fs.writeFileSync(configPath, JSON.stringify(configJson, null, 2), "utf8");

  const stderrBuf: string[] = [];
  const child = spawn(
    HARNESS_BIN,
    [
      "serve",
      "--no-open",
      "--port",
      String(port),
      "--data-dir",
      dataDir,
      "--auth-dir",
      authDir,
      "--config",
      configPath,
    ],
    {
      cwd: REPO_ROOT,
      env: {
        ...process.env,
        HARNESS_E2E_MOCK_KEY: "e2e-mock-secret",
        HARNESS_AGY_BIN: "no-agy.exe",
      },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  child.stderr?.on("data", (chunk) => stderrBuf.push(String(chunk)));

  let client: HarnessRpcClient | null = null;

  t.after(async () => {
    client?.disconnect();
    await stopChild(child);
    await provider.close();
    await removeDirWithRetry(tmpRoot);
  });

  await waitForServerReady(child, port, stderrBuf);

  // 1. Read master token from authDir/auth.key and pair via /auth/pair/consume
  const masterToken = fs.readFileSync(path.join(authDir, "auth.key"), "utf8").trim();
  const pairRes = await fetch(`${origin}/auth/pair/consume`, {
    method: "POST",
    headers: {
      Origin: origin,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      code_or_token: masterToken,
      label: "e2e-web",
      client_kind: "web",
    }),
  });
  assert.equal(pairRes.status, 200, `pair failed: ${pairRes.status}`);
  const setCookie = pairRes.headers.get("set-cookie");
  assert.ok(setCookie, "expected set-cookie from /auth/pair/consume");
  const cookie = setCookie.split(";")[0].trim();

  // 2. Connect via real WebSocket + HarnessRpcClient
  let activeRawWs = null as WebSocket | null;
  const notifications: RpcNotification[] = [];
  const liveBlocks: LiveBlock[] = [];
  const sessionEvents: DurableEvent[] = [];
  let resumeSyncedCount = 0;

  let waitResolve: (() => void) | null = null;
  const notifyWaiters = () => {
    const r = waitResolve;
    if (r) {
      waitResolve = null;
      r();
    }
  };
  const waitUntil = async (pred: () => boolean, timeoutMs = STEP_MS, label = "condition") => {
    const deadline = Date.now() + timeoutMs;
    while (!pred()) {
      const rem = deadline - Date.now();
      if (rem <= 0) {
        throw new Error(`Timed out waiting for ${label}`);
      }
      await Promise.race([
        new Promise<void>((res) => {
          waitResolve = res;
        }),
        sleep(Math.min(rem, 100)),
      ]);
    }
  };

  let targetSessionId = "";

  client = new HarnessRpcClient({
    url: `ws://127.0.0.1:${port}/rpc`,
    WebSocketImpl: createAuthWebSocketImpl(origin, cookie, (ws) => {
      activeRawWs = ws;
    }),
    reconnectDelayMs: 50,
    maxReconnectDelayMs: 100,
    onNotification: (note) => {
      notifications.push(note);
      if (note.type === "baseline.commit") {
        for (const evt of note.baseline.timeline) {
          if (evt.stream_id === targetSessionId) {
            sessionEvents.push(evt);
          }
        }
      } else if (note.type === "stream.snapshot") {
        liveBlocks.push(note.block);
      } else if (note.type === "event") {
        if (note.event.stream_id === targetSessionId) {
          sessionEvents.push(note.event);
        }
      } else if (note.type === "resume.synced") {
        resumeSyncedCount += 1;
      }
      notifyWaiters();
    },
  });

  const init = await client.connect();
  assert.ok(init.capabilities.methods.includes("session.create"));
  assert.ok(init.capabilities.methods.includes("turn.send"));

  // 3. Create session & subscribe
  const created = await client.mutate("session.create", {
    workspace_id: "ws-e2e",
    title: "W11 E2E Session",
    baseline_tier: "med",
    policy_id: "default",
  });
  assert.ok(created.session_id);
  targetSessionId = created.session_id;
  assert.ok(targetSessionId, "expected session_id");

  await client.subscribe([targetSessionId], false);
  await waitUntil(() => notifications.some((n) => n.type === "baseline.commit"), STEP_MS, "baseline.commit");

  // 4. Turn 1: streaming SSE -> stream.snapshot -> message.finalized
  const expectedTurn1 = "Hello from mock provider!";
  provider.setChunks(["Hello ", "from ", "mock ", "provider!"], 30);

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Say hello" }],
    delivery: "queue",
  });

  await waitUntil(
    () =>
      sessionEvents.some(
        (e) =>
          e.type === "message.finalized" &&
          e.data?.role === "assistant" &&
          Boolean(e.data?.text) &&
          e.data?.text === expectedTurn1,
      ),
    STEP_MS,
    "turn 1 message.finalized",
  );

  assert.ok(liveBlocks.length >= 1, `expected at least 1 stream.snapshot live block, got ${liveBlocks.length}`);
  const finalized1 = sessionEvents.filter(
    (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
  );
  assert.equal(finalized1.length, 1);
  assert.equal(finalized1[0].data.text, expectedTurn1);

  // 5. Turn 2: forced disconnect mid-stream -> auto reconnect + resume/cursor -> seq contiguous & complete once
  const turn2Chunks = ["Part1 ", "Part2 ", "Part3 ", "Part4 ", "Part5 ", "Part6!"];
  const expectedTurn2 = turn2Chunks.join("");
  provider.setChunks(turn2Chunks, 60);

  const liveCountBeforeTurn2 = liveBlocks.length;
  const finalizedCountBeforeTurn2 = finalized1.length;

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Stream part two" }],
    delivery: "queue",
  });

  // Wait until at least one stream.snapshot arrives for turn 2, then force-close raw socket
  await waitUntil(() => liveBlocks.length > liveCountBeforeTurn2, STEP_MS, "turn 2 first stream.snapshot");
  assert.ok(activeRawWs, "expected active WebSocket instance");
  activeRawWs.close(4000, "simulated drop");

  // Wait for reconnect + resume.synced + turn 2 message.finalized
  await waitUntil(
    () =>
      resumeSyncedCount >= 1 &&
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length ===
        finalizedCountBeforeTurn2 + 1,
    STEP_MS,
    "resume.synced and turn 2 message.finalized",
  );

  // Verify seq continuity: strictly 1, 2, ..., N with no gaps and no duplicates
  const seqs = sessionEvents.map((e) => Number(e.seq));
  assert.ok(seqs.length > 0, "expected session events");
  assert.equal(seqs[0], 1, `expected first seq to be 1, got ${seqs[0]}`);
  for (let i = 1; i < seqs.length; i++) {
    assert.equal(
      seqs[i],
      seqs[i - 1] + 1,
      `seq gap or duplicate at index ${i}: prev=${seqs[i - 1]}, curr=${seqs[i]} (all: ${seqs.join(",")})`,
    );
  }

  const finalized2 = sessionEvents.filter(
    (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
  );
  assert.equal(finalized2.length, 2, "expected turn 2 finalized exactly once");
  assert.equal(finalized2[1].data.text, expectedTurn2);
});
