import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  HarnessRpcClient,
  RPC_SUBPROTOCOL,
  type RpcNotification,
  type WsConstructor,
  type WsLike,
} from "../src/rpcCore.ts";
import type { DurableEvent, LiveBlock } from "../src/types.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HARNESS_BIN =
  process.platform === "win32"
    ? "D:/harness-target/debug/harness.exe"
    : "D:/harness-target/debug/harness";

function getFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (!addr || typeof addr === "string") {
        srv.close(() => reject(new Error("failed to allocate port")));
        return;
      }
      const port = addr.port;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

interface MockProviderController {
  url: string;
  setChunks: (chunks: string[], delayMs?: number) => void;
  close: () => Promise<void>;
}

function startMockProvider(): Promise<MockProviderController> {
  let nextChunks = ["Hello ", "from ", "mock ", "provider!"];
  let chunkDelayMs = 25;

  const server = http.createServer((req, res) => {
    if (req.method === "POST" && req.url === "/v1/chat/completions") {
      req.resume();
      req.on("end", () => {
        const chunksToSend = [...nextChunks];
        const delay = chunkDelayMs;
        res.writeHead(200, {
          "Content-Type": "text/event-stream; charset=utf-8",
          "Cache-Control": "no-cache",
          Connection: "keep-alive",
        });

        let i = 0;
        const sendNext = () => {
          if (res.writableEnded || res.destroyed) return;
          if (i < chunksToSend.length) {
            const payload = {
              id: "chatcmpl_e2e",
              choices: [
                {
                  index: 0,
                  delta: { content: chunksToSend[i] },
                  finish_reason: null,
                },
              ],
            };
            res.write(`data: ${JSON.stringify(payload)}\n\n`);
            i += 1;
            setTimeout(sendNext, delay);
          } else {
            const finishPayload = {
              id: "chatcmpl_e2e",
              choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
            };
            res.write(`data: ${JSON.stringify(finishPayload)}\n\n`);
            const usagePayload = {
              id: "chatcmpl_e2e",
              choices: [],
              usage: {
                prompt_tokens: 10,
                completion_tokens: chunksToSend.length,
              },
            };
            res.write(`data: ${JSON.stringify(usagePayload)}\n\n`);
            res.write("data: [DONE]\n\n");
            res.end();
          }
        };
        setTimeout(sendNext, delay);
      });
      return;
    }
    res.writeHead(404);
    res.end("not found");
  });

  return new Promise((resolve, reject) => {
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      if (!addr || typeof addr === "string") {
        reject(new Error("mock provider failed to bind"));
        return;
      }
      resolve({
        url: `http://127.0.0.1:${addr.port}`,
        setChunks(chunks: string[], delayMs = 25) {
          nextChunks = chunks;
          chunkDelayMs = delayMs;
        },
        close() {
          return new Promise<void>((resClose) => {
            server.closeAllConnections?.();
            server.close(() => resClose());
          });
        },
      });
    });
  });
}

function createAuthWebSocketImpl(
  origin: string,
  cookie: string,
  onInstance?: (ws: WebSocket) => void,
): WsConstructor {
  return class NodeAuthWebSocket {
    private inner: WebSocket;

    constructor(url: string, protocols?: string | string[]) {
      const protoList = Array.isArray(protocols)
        ? protocols
        : protocols
          ? [protocols]
          : [RPC_SUBPROTOCOL];
      // Node 22/24 built-in undici WebSocket accepts { protocols, headers }
      this.inner = new (globalThis.WebSocket as unknown as new (
        u: string,
        opts: { protocols: string[]; headers: Record<string, string> },
      ) => WebSocket)(url, {
        protocols: protoList,
        headers: {
          Origin: origin,
          Cookie: cookie,
        },
      });
      onInstance?.(this.inner);
    }

    get readyState(): number {
      return this.inner.readyState;
    }

    send(data: string): void {
      this.inner.send(data);
    }

    close(code?: number, reason?: string): void {
      this.inner.close(code, reason);
    }

    addEventListener(type: string, listener: (ev: any) => void): void {
      this.inner.addEventListener(type, listener);
    }

    removeEventListener(type: string, listener: (ev: any) => void): void {
      this.inner.removeEventListener(type, listener);
    }
  } as unknown as WsConstructor;
}

async function waitForServerReady(
  child: ChildProcess,
  port: number,
  stderrBuf: string[],
): Promise<void> {
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(
        `harness serve exited early with code ${child.exitCode}: ${stderrBuf.join("")}`,
      );
    }
    try {
      const res = await fetch(`http://127.0.0.1:${port}/healthz`);
      if (res.ok) return;
    } catch {
      // retry
    }
    await sleep(50);
  }
  throw new Error(`harness serve did not become ready: ${stderrBuf.join("")}`);
}

async function stopChild(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null) return;
  const exitPromise = new Promise<void>((resolve) => {
    child.once("exit", () => resolve());
  });
  child.kill();
  await Promise.race([exitPromise, sleep(3000)]);
  if (child.exitCode === null) {
    child.kill("SIGKILL");
    await Promise.race([exitPromise, sleep(2000)]);
  }
}

async function removeDirWithRetry(dir: string): Promise<void> {
  for (let i = 0; i < 10; i++) {
    try {
      fs.rmSync(dir, { recursive: true, force: true });
      return;
    } catch {
      await sleep(100);
    }
  }
  fs.rmSync(dir, { recursive: true, force: true });
}

test("W11 e2e: harness serve + mock provider SSE + rpcCore streaming & resume", async (t) => {
  assert.ok(
    typeof globalThis.WebSocket === "function",
    "Node 22+ global WebSocket is required",
  );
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
  const port = await getFreePort();
  const origin = `http://127.0.0.1:${port}`;

  const configJson = {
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
      cwd: path.resolve(__dirname, "../.."),
      env: {
        ...process.env,
        HARNESS_E2E_MOCK_KEY: "e2e-mock-secret",
      },
      stdio: ["ignore", "pipe", "pipe"],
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
  let activeRawWs: WebSocket | null = null;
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
  const waitUntil = async (pred: () => boolean, timeoutMs = 10_000, label = "condition") => {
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
  const created = await client.mutate<{ session_id: string }>("session.create", {
    workspace_id: "ws-e2e",
    title: "W11 E2E Session",
    baseline_tier: "med",
    policy_id: "default",
  });
  targetSessionId = created.session_id;
  assert.ok(targetSessionId, "expected session_id");

  await client.subscribe([targetSessionId], false);
  await waitUntil(
    () => notifications.some((n) => n.type === "baseline.commit"),
    5000,
    "baseline.commit",
  );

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
        (e) => e.type === "message.finalized" && e.data?.text === expectedTurn1,
      ),
    10_000,
    "turn 1 message.finalized",
  );

  assert.ok(
    liveBlocks.length >= 1,
    `expected at least 1 stream.snapshot live block, got ${liveBlocks.length}`,
  );
  const finalized1 = sessionEvents.filter((e) => e.type === "message.finalized");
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
  await waitUntil(
    () => liveBlocks.length > liveCountBeforeTurn2,
    5000,
    "turn 2 first stream.snapshot",
  );
  assert.ok(activeRawWs, "expected active WebSocket instance");
  activeRawWs.close(4000, "simulated drop");

  // Wait for reconnect + resume.synced + turn 2 message.finalized
  await waitUntil(
    () =>
      resumeSyncedCount >= 1 &&
      sessionEvents.filter((e) => e.type === "message.finalized").length ===
        finalizedCountBeforeTurn2 + 1,
    10_000,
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

  const finalized2 = sessionEvents.filter((e) => e.type === "message.finalized");
  assert.equal(finalized2.length, 2, "expected turn 2 finalized exactly once");
  assert.equal(finalized2[1].data.text, expectedTurn2);
});
