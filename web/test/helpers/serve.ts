import { type ChildProcess, execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type { WsConstructor } from "../../src/rpc/client.ts";
import { RPC_SUBPROTOCOL } from "../../src/rpc/codec.ts";

/** Only a server that hangs may run into this: on a busy machine a single turn takes many seconds. */
export const STEP_MS = 60_000;

export const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");

// Respect the task build directory instead of testing a stale executable.
export const HARNESS_BIN =
  process.env.HARNESS_TEST_BIN ??
  path.join(
    process.env.CARGO_TARGET_DIR ?? path.join(REPO_ROOT, "target"),
    "debug",
    process.platform === "win32" ? "harness.exe" : "harness",
  );

export function sleep(ms: number): Promise<void> {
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

export function startMockProvider(): Promise<MockProviderController> {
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

export function createAuthWebSocketImpl(
  origin: string,
  cookie: string,
  onInstance?: (ws: WebSocket) => void,
): WsConstructor {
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

export async function waitForServerReady(child: ChildProcess, port: number, stderrBuf: string[]): Promise<void> {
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

export async function stopChild(child: ChildProcess): Promise<void> {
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

export async function removeDirWithRetry(dir: string): Promise<void> {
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
