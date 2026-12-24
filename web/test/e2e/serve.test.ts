import assert from "node:assert/strict";
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { HarnessRpcClient, RPC_SUBPROTOCOL, type RpcNotification, type WsConstructor } from "../../src/rpc/client.ts";
import type { DurableEvent, LiveBlock } from "../../src/types.ts";

/** Only a server that hangs may run into this: on a busy machine a single turn takes many seconds. */
const STEP_MS = 60_000;

const __dirname = path.dirname(fileURLToPath(import.meta.url));
// 使用当前任务的构建目录，不误测正在使用的旧程序 / Respect the task build directory instead of testing a stale executable.
const HARNESS_BIN =
  process.env.HARNESS_TEST_BIN ??
  path.join(
    process.env.CARGO_TARGET_DIR ?? path.resolve(__dirname, "../../../target"),
    "debug",
    process.platform === "win32" ? "harness.exe" : "harness",
  );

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

interface MockToolCallSpec {
  id: string;
  name: string;
  arguments: string;
}

interface MockSseResponse {
  chunks?: string[];
  toolCalls?: MockToolCallSpec[];
  delayMs?: number;
}

interface MockProviderController {
  url: string;
  setChunks: (chunks: string[], delayMs?: number) => void;
  setHandler: (fn: ((body: Record<string, unknown>) => MockSseResponse) | null) => void;
  close: () => Promise<void>;
}

function startMockProvider(): Promise<MockProviderController> {
  let nextChunks = ["Hello ", "from ", "mock ", "provider!"];
  let chunkDelayMs = 25;
  let customHandler: ((body: Record<string, unknown>) => MockSseResponse) | null = null;

  const server = http.createServer((req, res) => {
    if (req.method === "POST" && req.url === "/v1/chat/completions") {
      const bodyChunks: Buffer[] = [];
      req.on("data", (c) => bodyChunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
      req.on("end", () => {
        let parsedBody: Record<string, unknown> = {};
        try {
          const raw = Buffer.concat(bodyChunks).toString("utf8");
          if (raw.trim()) parsedBody = JSON.parse(raw) as Record<string, unknown>;
        } catch {
          parsedBody = {};
        }

        if (customHandler) {
          const spec = customHandler(parsedBody);
          res.writeHead(200, {
            "Content-Type": "text/event-stream; charset=utf-8",
            "Cache-Control": "no-cache",
            Connection: "keep-alive",
          });
          if (spec.toolCalls && spec.toolCalls.length > 0) {
            for (let idx = 0; idx < spec.toolCalls.length; idx += 1) {
              const tc = spec.toolCalls[idx];
              const deltaPayload = {
                id: "chatcmpl_e2e",
                choices: [
                  {
                    index: 0,
                    delta: {
                      tool_calls: [
                        {
                          index: idx,
                          id: tc.id,
                          type: "function",
                          function: { name: tc.name, arguments: tc.arguments },
                        },
                      ],
                    },
                    finish_reason: null,
                  },
                ],
              };
              res.write("data: " + JSON.stringify(deltaPayload) + "\n\n");
            }
            res.write(
              "data: " +
                JSON.stringify({
                  id: "chatcmpl_e2e",
                  choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
                }) +
                "\n\n",
            );
          } else {
            const chunks = spec.chunks ?? ["ok"];
            for (const ch of chunks) {
              res.write(
                "data: " +
                  JSON.stringify({
                    id: "chatcmpl_e2e",
                    choices: [{ index: 0, delta: { content: ch }, finish_reason: null }],
                  }) +
                  "\n\n",
              );
            }
            res.write(
              "data: " +
                JSON.stringify({
                  id: "chatcmpl_e2e",
                  choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
                }) +
                "\n\n",
            );
          }
          res.write(
            "data: " +
              JSON.stringify({
                id: "chatcmpl_e2e",
                choices: [],
                usage: { prompt_tokens: 10, completion_tokens: 5 },
              }) +
              "\n\n",
          );
          res.write("data: [DONE]\n\n");
          res.end();
          return;
        }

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
        setHandler(fn) {
          customHandler = fn;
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

function createAuthWebSocketImpl(origin: string, cookie: string, onInstance?: (ws: WebSocket) => void): WsConstructor {
  return class NodeAuthWebSocket {
    private inner: WebSocket;

    constructor(url: string, protocols?: string | string[]) {
      const protoList = Array.isArray(protocols) ? protocols : protocols ? [protocols] : [RPC_SUBPROTOCOL];
      // Node 22/24 built-in undici WebSocket accepts { protocols, headers }
      this.inner = new (
        globalThis.WebSocket as unknown as new (
          u: string,
          opts: { protocols: string[]; headers: Record<string, string> },
        ) => WebSocket
      )(url, {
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

async function waitForServerReady(child: ChildProcess, port: number, stderrBuf: string[]): Promise<void> {
  // A start takes about a second, and far longer while a build keeps every core busy.
  const deadline = Date.now() + 40_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`harness serve exited early with code ${child.exitCode}: ${stderrBuf.join("")}`);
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
  if (child.exitCode === null) {
    const exitPromise = new Promise<void>((resolve) => {
      child.once("exit", () => resolve());
    });
    if (process.platform === "win32" && child.pid) {
      try {
        execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", timeout: 3000 });
      } catch {
        try {
          child.kill();
        } catch {
          /* ignore */
        }
      }
      await Promise.race([exitPromise, sleep(2500)]);
    } else {
      child.kill();
      await Promise.race([exitPromise, sleep(3000)]);
      if (child.exitCode === null) {
        child.kill("SIGKILL");
        await Promise.race([exitPromise, sleep(2000)]);
      }
    }
  }
  child.stdout?.destroy();
  child.stderr?.destroy();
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
  const port = await getFreePort();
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
      cwd: path.resolve(__dirname, "../../.."),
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
  const created = await client.mutate<{ session_id: string }>("session.create", {
    workspace_id: "ws-e2e",
    title: "W11 E2E Session",
    baseline_tier: "med",
    policy_id: "default",
  });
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
test("W11 e2e: real tool execution and permission/sandbox gate via harness serve", async (t) => {
  assert.ok(fs.existsSync(HARNESS_BIN), "expected compiled binary at " + HARNESS_BIN);

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "harness-e2e-tools-"));
  const dataDir = path.join(tmpRoot, "data");
  const authDir = path.join(tmpRoot, "auth");
  const wsDir = path.join(tmpRoot, "workspace");
  fs.mkdirSync(wsDir, { recursive: true });
  const sampleFile = path.join(wsDir, "sample.txt");
  const outsideFile = path.join(tmpRoot, "outside-secret.txt");
  fs.writeFileSync(sampleFile, "E2E_REAL_FILE_CONTENT_7391\n", "utf8");
  fs.writeFileSync(outsideFile, "FORBIDDEN_OUTSIDE_888\n", "utf8");
  const configPath = path.join(tmpRoot, "config.json");

  const provider = await startMockProvider();
  const port = await getFreePort();
  const origin = `http://127.0.0.1:${port}`;

  const capturedToolMessages: Array<{ tool_call_id?: string; content?: string }> = [];
  let turn1Step = 0;
  let turn2Step = 0;

  provider.setHandler((body) => {
    const bodyStr = JSON.stringify(body);
    if (bodyStr.includes("prefetch-classifier")) {
      return { chunks: [JSON.stringify({ action: "pass" })] };
    }
    const msgs = Array.isArray(body.messages)
      ? (body.messages as Array<{ role?: string; tool_call_id?: string; content?: string }>)
      : [];
    for (const m of msgs) {
      if (m.role === "tool" && m.tool_call_id) {
        const exists = capturedToolMessages.some((x) => x.tool_call_id === m.tool_call_id);
        if (!exists) {
          capturedToolMessages.push({ tool_call_id: m.tool_call_id, content: m.content });
        }
      }
    }
    const hasTurn2Prompt = msgs.some((m) => m.role === "user" && String(m.content).includes("Attempt forbidden calls"));
    if (!hasTurn2Prompt) {
      turn1Step += 1;
      if (turn1Step === 1) {
        return {
          toolCalls: [
            {
              id: "call_e2e_read_ok",
              name: "read",
              arguments: JSON.stringify({
                path: "sample.txt",
                rationale: "Read workspace sample.txt for real tool execution E2E check",
              }),
            },
          ],
        };
      }
      return { chunks: ["Verified sample.txt content"] };
    }
    turn2Step += 1;
    if (turn2Step === 1) {
      return {
        toolCalls: [
          {
            id: "call_e2e_read_outside",
            name: "read",
            arguments: JSON.stringify({
              path: "../outside-secret.txt",
              rationale: "Attempt outside workspace path read to verify sandbox boundary",
            }),
          },
        ],
      };
    }
    if (turn2Step === 2) {
      return {
        toolCalls: [
          {
            id: "call_e2e_write_unapproved",
            name: "write",
            arguments: JSON.stringify({
              path: "blocked_write.txt",
              content: "should-not-exist",
              rationale: "Attempt unapproved write under default policy to verify permission gate",
            }),
          },
        ],
      };
    }
    return { chunks: ["All forbidden tool calls rejected"] };
  });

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
      low: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "off" } },
      med: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "medium" } },
      high: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "high" } },
      xhigh: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "xhigh" } },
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
      cwd: path.resolve(__dirname, "../../.."),
      env: { ...process.env, HARNESS_E2E_MOCK_KEY: "e2e-mock-secret" },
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
  const masterToken = fs.readFileSync(path.join(authDir, "auth.key"), "utf8").trim();
  const pairRes = await fetch(`${origin}/auth/pair/consume`, {
    method: "POST",
    headers: { Origin: origin, "Content-Type": "application/json" },
    body: JSON.stringify({ code_or_token: masterToken, label: "e2e-tools", client_kind: "web" }),
  });
  assert.equal(pairRes.status, 200);
  const cookie = pairRes.headers.get("set-cookie")!.split(";")[0].trim();

  const sessionEvents: DurableEvent[] = [];
  let targetSessionId = "";
  let wake: (() => void) | null = null;
  const waitUntil = async (pred: () => boolean, timeoutMs = STEP_MS, label = "cond") => {
    const deadline = Date.now() + timeoutMs;
    while (!pred()) {
      const rem = deadline - Date.now();
      if (rem <= 0) throw new Error(`Timed out waiting for ${label}`);
      await Promise.race([
        new Promise<void>((r) => {
          wake = r;
        }),
        sleep(Math.min(rem, 100)),
      ]);
    }
  };

  client = new HarnessRpcClient({
    url: `ws://127.0.0.1:${port}/rpc`,
    WebSocketImpl: createAuthWebSocketImpl(origin, cookie, () => {}),
    onNotification: (note) => {
      if (note.type === "baseline.commit") {
        for (const evt of note.baseline.timeline) {
          if (evt.stream_id === targetSessionId) sessionEvents.push(evt);
        }
      } else if (note.type === "event" && note.event.stream_id === targetSessionId) {
        sessionEvents.push(note.event);
      }
      if (wake) {
        const r = wake;
        wake = null;
        r();
      }
    },
  });
  await client.connect();

  const created = await client.mutate<{ session_id: string }>("session.create", {
    workspace_id: wsDir,
    title: "W11 Tools E2E",
    baseline_tier: "med",
    policy_id: "default",
  });
  targetSessionId = created.session_id;
  await client.subscribe([targetSessionId], false);

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Read sample.txt" }],
    delivery: "queue",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 1,
    STEP_MS,
    "turn 1 message.finalized",
  );

  const readResult = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_read_ok");
  assert.ok(readResult, "expected tool result for call_e2e_read_ok");
  assert.ok(
    String(readResult.content).includes("E2E_REAL_FILE_CONTENT_7391"),
    "expected real file content in tool result, got: " + String(readResult.content),
  );

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Attempt forbidden calls" }],
    delivery: "queue",
  });
  await waitUntil(() => sessionEvents.some((e) => e.type === "permission.requested"), STEP_MS, "permission requested");
  const permission = sessionEvents.find((e) => e.type === "permission.requested")!;
  await client.mutate("permission.reply", { permission_id: permission.data.permission_id, decision: "reject" });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 2,
    STEP_MS,
    "turn 2 message.finalized",
  );

  const outsideRes = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_read_outside");
  assert.ok(outsideRes, "expected tool result for call_e2e_read_outside");
  assert.ok(!String(outsideRes.content).includes("FORBIDDEN_OUTSIDE_888"), "outside file must NOT be read");

  const writeRes = capturedToolMessages.find((m) => m.tool_call_id === "call_e2e_write_unapproved");
  assert.ok(writeRes, "expected tool result for call_e2e_write_unapproved");
  assert.ok(
    String(writeRes.content).includes("PERMISSION_DENIED"),
    "unapproved write should fail with PERMISSION_DENIED, got: " + String(writeRes.content),
  );
  assert.ok(
    sessionEvents.some((e) => e.type === "permission.requested"),
    "expected permission.requested event for unapproved write",
  );
  assert.equal(
    fs.existsSync(path.join(wsDir, "blocked_write.txt")),
    false,
    "unapproved write must NOT create file on disk",
  );
});

test("W12 e2e: persistent run_code h.read and vm.createContext isolation via harness serve", async (t) => {
  assert.ok(fs.existsSync(HARNESS_BIN), "expected compiled binary at " + HARNESS_BIN);

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "harness-e2e-w12-"));
  const dataDir = path.join(tmpRoot, "data");
  const authDir = path.join(tmpRoot, "auth");
  const wsDir = path.join(tmpRoot, "workspace");
  fs.mkdirSync(wsDir, { recursive: true });
  const targetFile = path.join(wsDir, "secret_note.txt");
  fs.writeFileSync(targetFile, "W12_REAL_RUN_CODE_CONTENT_9021\n", "utf8");
  const configPath = path.join(tmpRoot, "config.json");

  const provider = await startMockProvider();
  const port = await getFreePort();
  const origin = `http://127.0.0.1:${port}`;

  const capturedToolMessages: Array<{ tool_call_id: string; content: unknown }> = [];
  const advertisedToolNames: string[][] = [];
  let turn1Step = 0;
  let turn2Step = 0;

  provider.setHandler((body) => {
    const bodyStr = JSON.stringify(body);
    if (bodyStr.includes("prefetch-classifier")) {
      return { chunks: [JSON.stringify({ action: "pass" })] };
    }
    if (Array.isArray(body.tools)) {
      const names = (body.tools as Array<{ function?: { name?: string }; name?: string }>)
        .map((tool) => tool.function?.name ?? tool.name ?? "")
        .filter(Boolean);
      advertisedToolNames.push(names);
    }
    const msgs = Array.isArray(body.messages)
      ? (body.messages as Array<{ role?: string; tool_call_id?: string; content?: unknown }>)
      : [];
    for (const m of msgs) {
      if (m.role === "tool" && m.tool_call_id) {
        if (!capturedToolMessages.some((x) => x.tool_call_id === m.tool_call_id)) {
          capturedToolMessages.push({ tool_call_id: m.tool_call_id, content: m.content });
        }
      }
    }
    const isTurn2 = msgs.some((m) => m.role === "user" && String(m.content).includes("Verify VM isolation"));
    if (!isTurn2) {
      turn1Step += 1;
      if (turn1Step === 1) {
        return {
          toolCalls: [
            {
              id: "call_w12_run_1",
              name: "run_code",
              arguments: JSON.stringify({
                rationale: "Read secret_note.txt with h.read and set a global variable in VM",
                code: "globalThis.w12CrossTurnSecret = 'LEAKED_999'; const f = await h.read('secret_note.txt'); return f.content;",
              }),
            },
          ],
        };
      }
      return { chunks: ["Turn 1 run_code complete"] };
    }

    turn2Step += 1;
    if (turn2Step === 1) {
      return {
        toolCalls: [
          {
            id: "call_w12_run_2",
            name: "run_code",
            arguments: JSON.stringify({
              rationale: "Verify global variable from previous run_code call is undefined",
              code: "return { globalType: typeof globalThis.w12CrossTurnSecret, bareType: typeof w12CrossTurnSecret };",
            }),
          },
        ],
      };
    }
    return { chunks: ["Turn 2 isolation verified"] };
  });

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
      low: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "off" } },
      med: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "medium" } },
      high: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "high" } },
      xhigh: { primary: { provider_id: "mock-openai", model_id: "mock-model", default_thinking: "xhigh" } },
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
      cwd: path.resolve(__dirname, "../../.."),
      env: { ...process.env, HARNESS_E2E_MOCK_KEY: "e2e-mock-secret" },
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
  const masterToken = fs.readFileSync(path.join(authDir, "auth.key"), "utf8").trim();
  const pairRes = await fetch(`${origin}/auth/pair/consume`, {
    method: "POST",
    headers: { Origin: origin, "Content-Type": "application/json" },
    body: JSON.stringify({ code_or_token: masterToken, label: "e2e-w12", client_kind: "web" }),
  });
  assert.equal(pairRes.status, 200);
  const cookie = pairRes.headers.get("set-cookie")!.split(";")[0].trim();

  const sessionEvents: DurableEvent[] = [];
  let targetSessionId = "";
  let wake: (() => void) | null = null;
  const waitUntil = async (pred: () => boolean, timeoutMs = STEP_MS, label = "cond") => {
    const deadline = Date.now() + timeoutMs;
    while (!pred()) {
      const rem = deadline - Date.now();
      if (rem <= 0) throw new Error(`Timed out waiting for ${label}`);
      await Promise.race([
        new Promise<void>((r) => {
          wake = r;
        }),
        sleep(Math.min(rem, 100)),
      ]);
    }
  };

  client = new HarnessRpcClient({
    url: `ws://127.0.0.1:${port}/rpc`,
    WebSocketImpl: createAuthWebSocketImpl(origin, cookie, () => {}),
    onNotification: (note) => {
      if (note.type === "baseline.commit") {
        for (const evt of note.baseline.timeline) {
          if (evt.stream_id === targetSessionId) sessionEvents.push(evt);
        }
      } else if (note.type === "event" && note.event.stream_id === targetSessionId) {
        sessionEvents.push(note.event);
      }
      if (wake) {
        const r = wake;
        wake = null;
        r();
      }
    },
  });
  await client.connect();

  const created = await client.mutate<{ session_id: string }>("session.create", {
    workspace_id: wsDir,
    title: "W12 run_code E2E",
    baseline_tier: "med",
    policy_id: "default",
  });
  targetSessionId = created.session_id;
  await client.subscribe([targetSessionId], false);

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Read secret_note.txt via run_code" }],
    delivery: "queue",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 1,
    STEP_MS,
    "turn 1 message.finalized",
  );

  assert.ok(advertisedToolNames.length >= 1);
  assert.ok(
    advertisedToolNames[0].includes("run_code"),
    "ultra_saver must advertise run_code, got: " + JSON.stringify(advertisedToolNames[0]),
  );

  const run1Res = capturedToolMessages.find((m) => m.tool_call_id === "call_w12_run_1");
  assert.ok(run1Res, "expected tool result for call_w12_run_1");
  const returnPrefix = "[run_code] return: ";
  const returned = (content: unknown) => {
    const note = String(content)
      .split("\n")
      .findLast((l) => l.startsWith(returnPrefix));
    assert.ok(note, "expected a return note in: " + String(content));
    return note.slice(returnPrefix.length);
  };
  assert.equal(returned(run1Res.content), "W12_REAL_RUN_CODE_CONTENT_9021");

  await client.mutate("turn.send", {
    session_id: targetSessionId,
    content: [{ type: "text", text: "Verify VM isolation" }],
    delivery: "queue",
  });
  await waitUntil(
    () =>
      sessionEvents.filter(
        (e) => e.type === "message.finalized" && e.data?.role === "assistant" && Boolean(e.data?.text),
      ).length >= 2,
    STEP_MS,
    "turn 2 message.finalized",
  );

  const run2Res = capturedToolMessages.find((m) => m.tool_call_id === "call_w12_run_2");
  assert.ok(run2Res, "expected tool result for call_w12_run_2");
  assert.deepEqual(JSON.parse(returned(run2Res.content)), { globalType: "undefined", bareType: "undefined" });
});
