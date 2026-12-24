// Shared zero-dependency stdio MCP server for Harness (W14 / W13b).
// The Rust loopback provides the complete per-session catalog.
// Both catalog reads and tool calls use the same authenticated Harness loopback endpoint.

import { randomUUID } from "node:crypto";
import http from "node:http";
import https from "node:https";
import net from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { isMain } from "../is-main.mjs";

export const DEFAULT_CATALOG_TIMEOUT_MS = 3_000;
// 只是兜底：工具时限由服务端管，等子代理最长 3600 秒，同步子代理没有上限；断线、取消、关闭都会立刻中止请求。
// Backstop only. The server owns tool limits: a child wait may take 3600 s and a synchronous child has none.
// A lost connection, a cancel or a closed pipe still ends the request at once.
export const DEFAULT_CALL_TIMEOUT_MS = 24 * 3_600_000;
export const DEFAULT_HANDOFF_TIMEOUT_MS = 60_000;
// Nobody listens for a moment while one brain hands the port to the next.
const CONNECT_RETRY_MS = 10_000;
const PROGRESS_INTERVAL_MS = 30_000;

function parseTimeoutMs(raw, fallback) {
  if (raw === undefined || raw === null || raw === "") return fallback;
  const n = Number(raw);
  return Number.isFinite(n) && n > 0 ? Math.floor(n) : fallback;
}

function isPipeClosedError(err) {
  const code = err?.code;
  return code === "EPIPE" || code === "ERR_STREAM_DESTROYED" || code === "EOF";
}

export function hasHarnessEnv(env = process.env) {
  const endpoint = String(env.HARNESS_MCP_ENDPOINT ?? "").trim();
  const token = String(env.HARNESS_MCP_TOKEN ?? "").trim();
  return endpoint.length > 0 && token.length > 0;
}

function requestHarness(endpoint, token, { payload, list = false, catalog, key, reattach, sdkId, signal, timeoutMs }) {
  return new Promise((resolve, reject) => {
    let parsedUrl;
    try {
      parsedUrl = new URL(endpoint);
    } catch (err) {
      reject(new Error(`MCP_INVALID_ENDPOINT: ${err?.message ?? err}`));
      return;
    }

    const effectiveTimeoutMs = parseTimeoutMs(timeoutMs, list ? DEFAULT_CATALOG_TIMEOUT_MS : DEFAULT_CALL_TIMEOUT_MS);
    const timeoutMsg = list ? "MCP catalog request timed out" : "MCP tool call timed out";

    let settled = false;
    let timer = null;
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
      fn(value);
    };

    const body = list ? undefined : JSON.stringify(payload);
    const mod = parsedUrl.protocol === "https:" ? https : http;
    const req = mod.request(
      parsedUrl,
      {
        signal,
        // A connection of its own for each call: a pooled one may lead to a brain that has just handed over. It is
        // closed then, and the call breaks off although no brain has read it.
        ...(!list && { agent: false }),
        method: list ? "GET" : "POST",
        headers: {
          "X-Harness-Mcp-Token": token,
          ...(key ? { "X-Harness-Mcp-Call-Key": key } : {}),
          ...(sdkId ? { "X-Harness-Sdk-Tool-Use-Id": sdkId } : {}),
          ...(reattach ? { "X-Harness-Mcp-Reattach": "1" } : {}),
          ...(catalog ? { "X-Harness-Mcp-Catalog": catalog } : {}),
          ...(!list
            ? {
                "Content-Type": "application/json",
                "Content-Length": Buffer.byteLength(body),
              }
            : {}),
        },
      },
      (res) => {
        const chunks = [];
        res.on("error", (err) => finish(reject, new Error(`MCP_TRANSPORT_ERROR: ${err.message}`)));
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => {
          const raw = Buffer.concat(chunks).toString("utf8");
          let data = null;
          try {
            data = raw ? JSON.parse(raw) : null;
          } catch {
            data = null;
          }
          if (res.statusCode >= 200 && res.statusCode < 300 && data && typeof data === "object") {
            finish(resolve, data);
            return;
          }
          const detail = data?.output ?? (raw || res.statusMessage || "unknown error");
          finish(reject, new Error(`MCP_HTTP_${res.statusCode}: ${detail}`));
        });
        res.on("close", () => {
          if (!res.complete) {
            finish(reject, new Error("MCP_TRANSPORT_ERROR: response closed before completion"));
          }
        });
      },
    );

    timer = setTimeout(() => {
      const err = new Error(`MCP_TIMEOUT: ${timeoutMsg} after ${effectiveTimeoutMs}ms`);
      finish(reject, err);
      req.destroy(err);
    }, effectiveTimeoutMs);
    timer.unref?.();

    req.on("error", (err) => finish(reject, new Error(`MCP_TRANSPORT_ERROR: ${err.message}`, { cause: err })));
    req.end(body);
  });
}

// The per-deploy status book belongs to the keeper, even when neither brain is alive.
// Only an explicit, authenticated handoff response takes this path. An arbitrary broken
// HTTP connection is not evidence that a call was never started.
function keeperStatus(endpoint, id, signal, timeoutMs = 2_000) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason ?? new Error("aborted"));
      return;
    }
    let settled = false;
    const socket = net.createConnection(endpoint);
    const onAbort = () => {
      const err = signal.reason ?? new Error("aborted");
      finish(reject, err);
      socket.destroy(err);
    };
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      signal?.removeEventListener("abort", onAbort);
      fn(value);
    };
    signal?.addEventListener("abort", onAbort, { once: true });

    socket.setEncoding("utf8");
    const socketTimeout = Math.max(1, Math.min(2_000, timeoutMs));
    socket.setTimeout(socketTimeout, () => {
      const err = new Error("keeper status timed out");
      finish(reject, err);
      socket.destroy(err);
    });
    let text = "";
    socket.on("connect", () => socket.write(JSON.stringify({ op: "keeper_status", deploy_id: id }) + "\n"));
    socket.on("data", (part) => {
      text += part;
      if (!text.includes("\n")) return;
      try {
        finish(resolve, JSON.parse(text.slice(0, text.indexOf("\n"))));
      } catch (e) {
        finish(reject, e);
      }
      socket.destroy();
    });
    socket.on("error", (err) => finish(reject, err));
    socket.on("close", () => finish(reject, new Error("keeper closed before returning hot deploy status")));
  });
}

export async function waitForHandoff(handoff, signal, timeoutMs = DEFAULT_HANDOFF_TIMEOUT_MS) {
  const effectiveTimeoutMs = parseTimeoutMs(timeoutMs, DEFAULT_HANDOFF_TIMEOUT_MS);
  const deadline = Date.now() + effectiveTimeoutMs;
  // Queued includes old brain rendezvous and the bounded single rollback attempt.
  let busySince;
  for (;;) {
    signal?.throwIfAborted();
    const remaining = deadline - Date.now();
    if (remaining <= 0) {
      throw new Error(`HOT_HANDOFF_TIMEOUT: timed out waiting for hot deploy verdict after ${effectiveTimeoutMs}ms`);
    }
    let reply;
    try {
      reply = await keeperStatus(handoff.keeper, handoff.deploy_id, signal, remaining);
    } catch (error) {
      signal?.throwIfAborted();
      busySince ??= Date.now();
      if (error.code !== "EBUSY" || Date.now() - busySince >= 2_000) throw error; // Windows pipe instance is between accepts.
      const left = deadline - Date.now();
      if (left <= 0) {
        throw new Error(`HOT_HANDOFF_TIMEOUT: timed out waiting for hot deploy verdict after ${effectiveTimeoutMs}ms`);
      }
      await delay(Math.min(100, left), undefined, signal ? { signal } : undefined);
      continue;
    }
    busySince = undefined;
    switch (reply.status?.status) {
      case "queued": {
        const left = deadline - Date.now();
        if (left <= 0) {
          throw new Error(
            `HOT_HANDOFF_TIMEOUT: timed out waiting for hot deploy verdict after ${effectiveTimeoutMs}ms`,
          );
        }
        await delay(Math.min(200, left), undefined, signal ? { signal } : undefined);
        break;
      }
      case "switched":
      case "not_switched":
        return;
      case "rolled_back":
        throw new Error("HOT_ROLLED_BACK: " + reply.status.reason);
      case "recovery_failed":
        throw new Error("HOT_RECOVERY_FAILED: " + reply.status.reason);
      default:
        throw new Error("keeper returned no verdict for this hot deploy");
    }
  }
}

export async function forwardToolCall(endpoint, token, payload, catalog, sdkId, signal, options = {}) {
  const callTimeoutMs = parseTimeoutMs(
    options?.callTimeoutMs ?? process.env.HARNESS_MCP_CALL_TIMEOUT_MS,
    DEFAULT_CALL_TIMEOUT_MS,
  );
  const handoffTimeoutMs = parseTimeoutMs(
    options?.handoffTimeoutMs ?? process.env.HARNESS_MCP_HANDOFF_TIMEOUT_MS,
    DEFAULT_HANDOFF_TIMEOUT_MS,
  );
  try {
    const key = randomUUID(); // JSON-RPC ids can start again at 1 in every adapter.
    let reattach = false;
    let data;
    let handoffDeadline = null;
    let refusedSince;
    for (;;) {
      try {
        data = await requestHarness(endpoint, token, {
          payload,
          catalog,
          key,
          reattach,
          sdkId,
          signal,
          timeoutMs: callTimeoutMs,
        });
      } catch (err) {
        // Only a refused connection proves that no brain has seen the call.
        if (err.cause?.code !== "ECONNREFUSED") throw err;
        refusedSince ??= Date.now();
        if (Date.now() - refusedSince >= Math.min(CONNECT_RETRY_MS, handoffTimeoutMs)) throw err;
        await delay(100, undefined, signal ? { signal } : undefined);
        continue;
      }
      refusedSince = undefined;
      const h = data.handoff;
      if (!h || !["not_started", "reattach"].includes(h.resend)) break;
      reattach ||= h.resend === "reattach";
      if (handoffDeadline === null) {
        handoffDeadline = Date.now() + handoffTimeoutMs;
      }
      const remainingHandoffMs = handoffDeadline - Date.now();
      if (remainingHandoffMs <= 0) {
        throw new Error(`HOT_HANDOFF_TIMEOUT: timed out waiting for hot deploy verdict after ${handoffTimeoutMs}ms`);
      }
      await waitForHandoff(h, signal, remainingHandoffMs);
    }
    const text = typeof data.output === "string" ? data.output : JSON.stringify(data);
    return {
      content: Array.isArray(data.content) ? data.content : [{ type: "text", text }],
      isError: typeof data.is_error === "boolean" ? data.is_error : !data.ok,
    };
  } catch (err) {
    return { content: [{ type: "text", text: err.message }], isError: true };
  }
}

export function createMcpHandler(env = process.env, notify = null) {
  const server = env.HARNESS_MCP_SERVER;
  const prefix = server ? `mcp__${server}__` : "";
  const catalogTimeoutMs = parseTimeoutMs(env.HARNESS_MCP_CATALOG_TIMEOUT_MS, DEFAULT_CATALOG_TIMEOUT_MS);
  const callTimeoutMs = parseTimeoutMs(env.HARNESS_MCP_CALL_TIMEOUT_MS, DEFAULT_CALL_TIMEOUT_MS);
  const handoffTimeoutMs = parseTimeoutMs(env.HARNESS_MCP_HANDOFF_TIMEOUT_MS, DEFAULT_HANDOFF_TIMEOUT_MS);
  const pending = new Map();

  async function handleMessage(msg) {
    if (!msg || typeof msg !== "object") return null;
    const { id, method, params } = msg;
    if (method === "notifications/cancelled") {
      pending.get(params?.requestId)?.controller.abort();
      return null;
    }
    if (id === undefined || id === null) return null;

    if (method === "initialize") {
      return {
        jsonrpc: "2.0",
        id,
        result: {
          protocolVersion: typeof params?.protocolVersion === "string" ? params.protocolVersion : "2024-11-05",
          capabilities: { tools: {} },
          serverInfo: { name: "harness-tools", version: "0.1.0" },
        },
      };
    }

    if (method === "ping") {
      return { jsonrpc: "2.0", id, result: {} };
    }

    if (method === "tools/list") {
      const catalog = env.HARNESS_MCP_CATALOG;
      const controller = new AbortController();
      pending.set(id, { method, controller });
      try {
        if (!hasHarnessEnv(env))
          throw new Error("HARNESS_MCP_UNAVAILABLE: HARNESS_MCP_ENDPOINT and HARNESS_MCP_TOKEN are required");
        if (server && !catalog)
          throw new Error("MCP_CATALOG_REQUIRED: scoped tool discovery requires a pinned catalog");
        const data = await requestHarness(env.HARNESS_MCP_ENDPOINT.trim(), env.HARNESS_MCP_TOKEN.trim(), {
          list: true,
          catalog,
          signal: controller.signal,
          timeoutMs: catalogTimeoutMs,
        });
        if (controller.signal.aborted) return null;
        if (
          !Array.isArray(data.tools) ||
          !data.tools.every((tool) => typeof tool?.name === "string" && tool.inputSchema?.type === "object")
        ) {
          throw new Error("MCP_INVALID_CATALOG: expected tool definitions");
        }
        const tools = server
          ? data.tools
              .filter((tool) => tool.name.startsWith(prefix))
              .map((tool) => ({ ...tool, name: tool.name.slice(prefix.length) }))
          : env.HARNESS_MCP_BUILTINS_ONLY === "true"
            ? data.tools.filter((tool) => !tool.name.startsWith("mcp__"))
            : data.tools;
        return { jsonrpc: "2.0", id, result: { tools } };
      } catch (err) {
        if (controller.signal.aborted) return null;
        return { jsonrpc: "2.0", id, error: { code: -32603, message: String(err?.message ?? err) } };
      } finally {
        pending.delete(id);
      }
    }

    if (method === "tools/call") {
      if (!hasHarnessEnv(env) || (server && !env.HARNESS_MCP_CATALOG)) {
        return {
          jsonrpc: "2.0",
          id,
          result: {
            content: [
              {
                type: "text",
                text: "HARNESS_MCP_UNAVAILABLE: HARNESS_MCP_ENDPOINT and HARNESS_MCP_TOKEN are required",
              },
            ],
            isError: true,
          },
        };
      }
      const endpoint = String(env.HARNESS_MCP_ENDPOINT).trim();
      const token = String(env.HARNESS_MCP_TOKEN).trim();
      const name = String(params?.name ?? "");
      const args = params?.arguments && typeof params.arguments === "object" ? params.arguments : {};
      const controller = new AbortController();
      pending.set(id, { method, controller });
      // 长等待期间定期报进度，让客户端知道调用还活着 / Progress tells the client that a long wait is still alive.
      const progressToken = params?._meta?.progressToken;
      let progress = 0;
      const beat =
        notify && progressToken !== undefined && progressToken !== null
          ? setInterval(
              () =>
                notify({
                  jsonrpc: "2.0",
                  method: "notifications/progress",
                  params: { progressToken, progress: ++progress },
                }),
              PROGRESS_INTERVAL_MS,
            )
          : null;
      beat?.unref?.();
      try {
        const result = await forwardToolCall(
          endpoint,
          token,
          {
            name: prefix + name,
            arguments: args,
            call_id: String(id),
          },
          env.HARNESS_MCP_CATALOG,
          params?._meta?.["claudecode/toolUseId"],
          controller.signal,
          { callTimeoutMs, handoffTimeoutMs },
        );
        return controller.signal.aborted ? null : { jsonrpc: "2.0", id, result };
      } finally {
        clearInterval(beat);
        pending.delete(id);
      }
    }

    return {
      jsonrpc: "2.0",
      id,
      error: { code: -32601, message: `method not found: ${method}` },
    };
  }

  handleMessage.abortAll = () => {
    for (const entry of [...pending.values()]) {
      entry.controller.abort();
    }
  };

  handleMessage.abortCalls = () => {
    for (const entry of [...pending.values()]) {
      if (entry.method === "tools/call") {
        entry.controller.abort();
      }
    }
  };

  return handleMessage;
}

export function runStdioServer({
  stdin = process.stdin,
  stdout = process.stdout,
  env = process.env,
  exit = (code) => process.exit(code),
} = {}) {
  const handle = createMcpHandler(env, (msg) => send(msg));
  let buf = "";
  let pending = 0;
  let ended = false;
  let stdoutClosed = false;
  let exited = false;

  const finishExit = (code) => {
    if (exited) return;
    exited = true;
    exit(code);
  };

  const maybeExit = () => {
    if (ended && pending === 0) finishExit(0);
  };

  const abortOnPipeClose = (code = 0) => {
    stdoutClosed = true;
    ended = true;
    handle.abortAll();
    stdin.pause?.();
    finishExit(code);
  };

  stdout.on("error", (err) => {
    if (isPipeClosedError(err)) {
      abortOnPipeClose(0);
      return;
    }
    abortOnPipeClose(1);
  });

  const send = (obj) => {
    if (!obj || stdoutClosed || stdout.destroyed || stdout.writableEnded) return;
    try {
      stdout.write(JSON.stringify(obj) + "\n");
    } catch (err) {
      if (isPipeClosedError(err)) {
        abortOnPipeClose(0);
        return;
      }
      throw err;
    }
  };

  stdin.setEncoding?.("utf8");
  stdin.on("data", (chunk) => {
    if (ended || stdoutClosed) return;
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        send({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
        continue;
      }
      pending += 1;
      handle(msg)
        .then((resp) => send(resp))
        .catch((err) => {
          if (msg && msg.id !== undefined && msg.id !== null) {
            send({ jsonrpc: "2.0", id: msg.id, error: { code: -32603, message: String(err?.message ?? err) } });
          }
        })
        .finally(() => {
          pending -= 1;
          maybeExit();
        });
    }
  });

  const onStdinClosed = () => {
    if (ended) return;
    ended = true;
    // Abort long-running tool calls when the client closes stdin, while allowing
    // bounded one-shot discovery requests (tools/list via piped stdio) to reply.
    handle.abortCalls();
    maybeExit();
  };

  stdin.once("end", onStdinClosed);
  stdin.once("close", onStdinClosed);

  return { handle };
}

if (isMain(import.meta.url)) {
  runStdioServer();
}
