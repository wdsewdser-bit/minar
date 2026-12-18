// Shared zero-dependency stdio MCP server for Harness (W14 / W13b).
// The Rust loopback provides the complete per-session catalog.
// Both catalog reads and tool calls use the same authenticated Harness loopback endpoint.
import http from 'node:http';
import net from 'node:net';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import https from 'node:https';
import path from 'node:path';
import { fileURLToPath } from 'node:url';


export function hasHarnessEnv(env = process.env) {
  const endpoint = String(env.HARNESS_MCP_ENDPOINT ?? '').trim();
  const token = String(env.HARNESS_MCP_TOKEN ?? '').trim();
  return endpoint.length > 0 && token.length > 0;
}

function requestHarness(endpoint, token, { payload, list = false, catalog, key, reattach, sdkId, signal }) {
  return new Promise((resolve, reject) => {
    let parsedUrl;
    try {
      parsedUrl = new URL(endpoint);
    } catch (err) {
      reject(new Error(`MCP_INVALID_ENDPOINT: ${err?.message ?? err}`));
      return;
    }

    const body = list ? undefined : JSON.stringify(payload);
    const mod = parsedUrl.protocol === 'https:' ? https : http;
    const req = mod.request(
      parsedUrl,
      {
        signal,
        method: list ? 'GET' : 'POST',
        headers: {
          'X-Harness-Mcp-Token': token,
          ...(key ? { 'X-Harness-Mcp-Call-Key': key } : {}),
          ...(sdkId ? { 'X-Harness-Sdk-Tool-Use-Id': sdkId } : {}),
          ...(reattach ? { 'X-Harness-Mcp-Reattach': '1' } : {}),
          ...(catalog ? { 'X-Harness-Mcp-Catalog': catalog } : {}),
          ...(!list ? {
            'Content-Type': 'application/json',
            'Content-Length': Buffer.byteLength(body),
          } : {}),
        },
      },
      (res) => {
        const chunks = [];
        res.on('error', (err) => reject(new Error(`MCP_TRANSPORT_ERROR: ${err.message}`)));
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('end', () => {
          const raw = Buffer.concat(chunks).toString('utf8');
          let data = null;
          try {
            data = raw ? JSON.parse(raw) : null;
          } catch {
            data = null;
          }
          if (res.statusCode >= 200 && res.statusCode < 300 && data && typeof data === 'object') {
            resolve(data);
            return;
          }
          const detail = data?.output ?? (raw || res.statusMessage || 'unknown error');
          reject(new Error(`MCP_HTTP_${res.statusCode}: ${detail}`));
        });
      },
    );

    // A catalog has no approvals to wait for; tool calls may wait indefinitely.
    req.setTimeout(list ? 3_000 : 0, () => req.destroy(new Error('MCP catalog request timed out')));
    req.on('error', (err) => reject(new Error(`MCP_TRANSPORT_ERROR: ${err.message}`)));
    req.end(body);
  });
}

// The per-deploy status book belongs to the keeper, even when neither brain is alive.
// Only an explicit, authenticated handoff response takes this path. An arbitrary broken
// HTTP connection is not evidence that a call was never started.
function keeperStatus(endpoint, id) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection(endpoint);
    socket.setEncoding('utf8');
    socket.setTimeout(2_000, () => socket.destroy(new Error('keeper status timed out')));
    let text = '';
    socket.on('connect', () => socket.write(JSON.stringify({ op: 'keeper_status', deploy_id: id }) + '\n'));
    socket.on('data', (part) => {
      text += part;
      if (!text.includes('\n')) return;
      try { resolve(JSON.parse(text.slice(0, text.indexOf('\n')))); } catch (e) { reject(e); }
      socket.destroy();
    });
    socket.on('error', reject);
    socket.on('close', () => reject(new Error('keeper closed before returning hot deploy status')));
  });
}

async function waitForHandoff(handoff, signal) {
  // Queued includes old brain rendezvous and the bounded single rollback attempt.
  let busySince;
  for (;;) {
    signal?.throwIfAborted();
    let reply;
    try { reply = await keeperStatus(handoff.keeper, handoff.deploy_id); }
    catch (error) {
      busySince ??= Date.now();
      if (error.code !== 'EBUSY' || Date.now() - busySince >= 2_000) throw error; // Windows pipe instance is between accepts.
      await delay(100); continue;
    }
    busySince = undefined;
    switch (reply.status?.status) {
      case 'queued': await delay(200); break;
      case 'switched':
      case 'not_switched': return;
      case 'rolled_back': throw new Error('HOT_ROLLED_BACK: ' + reply.status.reason);
      case 'recovery_failed': throw new Error('HOT_RECOVERY_FAILED: ' + reply.status.reason);
      default: throw new Error('keeper returned no verdict for this hot deploy');
    }
  }
}

export async function forwardToolCall(endpoint, token, payload, catalog, sdkId, signal) {
  try {
    const key = randomUUID(); // JSON-RPC ids can start again at 1 in every adapter.
    let reattach = false;
    let data;
    for (;;) {
      data = await requestHarness(endpoint, token, { payload, catalog, key, reattach, sdkId, signal });
      const h = data.handoff;
      if (!h || !['not_started', 'reattach'].includes(h.resend)) break;
      reattach ||= h.resend === 'reattach';
      await waitForHandoff(h, signal);
    }
    const text = typeof data.output === 'string' ? data.output : JSON.stringify(data);
    return {
      content: Array.isArray(data.content) ? data.content : [{ type: 'text', text }],
      isError: typeof data.is_error === 'boolean' ? data.is_error : !data.ok,
    };
  } catch (err) {
    return { content: [{ type: 'text', text: err.message }], isError: true };
  }
}

export function createMcpHandler(env = process.env) {
  const server = env.HARNESS_MCP_SERVER;
  const prefix = server ? `mcp__${server}__` : '';
  const pending = new Map();
  return async function handleMessage(msg) {
    if (!msg || typeof msg !== 'object') return null;
    const { id, method, params } = msg;
    if (method === 'notifications/cancelled') {
      pending.get(params?.requestId)?.abort();
      return null;
    }
    if (id === undefined || id === null) return null;

    if (method === 'initialize') {
      return {
        jsonrpc: '2.0',
        id,
        result: {
          protocolVersion: typeof params?.protocolVersion === 'string' ? params.protocolVersion : '2024-11-05',
          capabilities: { tools: {} },
          serverInfo: { name: 'harness-tools', version: '0.1.0' },
        },
      };
    }

    if (method === 'ping') {
      return { jsonrpc: '2.0', id, result: {} };
    }

    if (method === 'tools/list') {
      const catalog = env.HARNESS_MCP_CATALOG;
      try {
        if (!hasHarnessEnv(env)) throw new Error('HARNESS_MCP_UNAVAILABLE: HARNESS_MCP_ENDPOINT and HARNESS_MCP_TOKEN are required');
        if (server && !catalog) throw new Error('MCP_CATALOG_REQUIRED: scoped tool discovery requires a pinned catalog');
        const data = await requestHarness(env.HARNESS_MCP_ENDPOINT.trim(), env.HARNESS_MCP_TOKEN.trim(), { list: true, catalog });
        if (!Array.isArray(data.tools) || !data.tools.every(tool => typeof tool?.name === 'string' && tool.inputSchema?.type === 'object')) {
          throw new Error('MCP_INVALID_CATALOG: expected tool definitions');
        }
        const tools = server
          ? data.tools.filter(tool => tool.name.startsWith(prefix)).map(tool => ({ ...tool, name: tool.name.slice(prefix.length) }))
          : env.HARNESS_MCP_BUILTINS_ONLY === 'true'
            ? data.tools.filter(tool => !tool.name.startsWith('mcp__'))
            : data.tools;
        return { jsonrpc: '2.0', id, result: { tools } };
      } catch (err) {
        return { jsonrpc: '2.0', id, error: { code: -32603, message: String(err?.message ?? err) } };
      }
    }

    if (method === 'tools/call') {
      if (!hasHarnessEnv(env) || (server && !env.HARNESS_MCP_CATALOG)) {
        return {
          jsonrpc: '2.0',
          id,
          result: {
            content: [
              {
                type: 'text',
                text: 'HARNESS_MCP_UNAVAILABLE: HARNESS_MCP_ENDPOINT and HARNESS_MCP_TOKEN are required',
              },
            ],
            isError: true,
          },
        };
      }
      const endpoint = String(env.HARNESS_MCP_ENDPOINT).trim();
      const token = String(env.HARNESS_MCP_TOKEN).trim();
      const name = String(params?.name ?? '');
      const args = params?.arguments && typeof params.arguments === 'object' ? params.arguments : {};
      const controller = new AbortController();
      pending.set(id, controller);
      try {
        const result = await forwardToolCall(endpoint, token, {
          name: prefix + name,
          arguments: args,
          call_id: String(id),
        }, env.HARNESS_MCP_CATALOG, params?._meta?.['claudecode/toolUseId'], controller.signal);
        return controller.signal.aborted ? null : { jsonrpc: '2.0', id, result };
      } finally { pending.delete(id); }
    }

    return {
      jsonrpc: '2.0',
      id,
      error: { code: -32601, message: `method not found: ${method}` },
    };
  };
}

function runStdioServer() {
  const handle = createMcpHandler(process.env);
  const send = (obj) => {
    if (obj) process.stdout.write(JSON.stringify(obj) + '\n');
  };

  let buf = '';
  let pending = 0;
  let ended = false;
  const maybeExit = () => {
    if (ended && pending === 0) process.exit(0);
  };

  process.stdin.setEncoding('utf8');
  process.stdin.on('data', (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        send({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'parse error' } });
        continue;
      }
      pending += 1;
      handle(msg)
        .then((resp) => send(resp))
        .catch((err) => {
          if (msg && msg.id !== undefined && msg.id !== null) {
            send({ jsonrpc: '2.0', id: msg.id, error: { code: -32603, message: String(err?.message ?? err) } });
          }
        })
        .finally(() => {
          pending -= 1;
          maybeExit();
        });
    }
  });

  process.stdin.on('end', () => {
    ended = true;
    maybeExit();
  });
}

const isMain =
  typeof process.argv[1] === 'string' &&
  path.resolve(process.argv[1]).toLowerCase() === path.resolve(fileURLToPath(import.meta.url)).toLowerCase();

if (isMain) {
  runStdioServer();
}
