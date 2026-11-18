import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { harnessToolsForEnv } from './harness-tools.mjs';

test('rationale schema is required with minLength 15 only when enabled', () => {
  for (const tool of harnessToolsForEnv({ HARNESS_RATIONALE_REQUIRED: 'true' })) {
    assert.equal(tool.inputSchema.properties.rationale.minLength, 15);
    assert.ok(tool.inputSchema.required.includes('rationale'));
  }
  for (const tool of harnessToolsForEnv({})) {
    assert.ok(!tool.inputSchema.required.includes('rationale'));
    assert.equal(tool.inputSchema.properties.rationale.minLength, undefined);
  }
});

const SERVER_PATH = path.resolve(path.dirname(fileURLToPath(import.meta.url)), 'harness-tools.mjs');

function startStdioClient(env = {}) {
  const cleanEnv = { ...process.env };
  delete cleanEnv.HARNESS_MCP_ENDPOINT;
  delete cleanEnv.HARNESS_MCP_TOKEN;
  delete cleanEnv.HARNESS_MCP_CATALOG;
  const child = spawn(process.execPath, [SERVER_PATH], {
    env: { ...cleanEnv, ...env },
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  });

  let buf = '';
  const waiters = new Map();
  child.stdout.setEncoding('utf8');
  child.stdout.on('data', (d) => {
    buf += d;
    let idx;
    while ((idx = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, idx);
      buf = buf.slice(idx + 1);
      if (!line.trim()) continue;
      const msg = JSON.parse(line);
      const w = waiters.get(msg.id);
      if (w) {
        waiters.delete(msg.id);
        w(msg, line);
      }
    }
  });

  let nextId = 1;
  const call = (method, params = {}, { raw = false } = {}) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      const timer = setTimeout(() => {
        waiters.delete(id);
        reject(new Error(`timeout waiting for ${method}`));
      }, 10_000);
      waiters.set(id, (msg, line) => {
        clearTimeout(timer);
        resolve(raw ? line : msg);
      });
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    });

  const notify = (method, params = {}) => {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params }) + '\n');
  };

  const close = () =>
    new Promise((resolve) => {
      child.once('close', (code) => resolve(code));
      child.stdin.end();
    });

  return { call, notify, close };
}

test('initialize & tools/list returns empty when env vars are absent', async () => {
  const client = startStdioClient({});
  try {
    const init = await client.call('initialize', { protocolVersion: '2024-11-05' });
    assert.equal(init.result.protocolVersion, '2024-11-05');
    assert.equal(init.result.serverInfo.name, 'harness-tools');
    client.notify('notifications/initialized');

    const list = await client.call('tools/list');
    assert.deepEqual(list.result.tools, []);

    const callRes = await client.call('tools/call', { name: 'read', arguments: { path: 'a.txt' } });
    assert.equal(callRes.result.isError, true);
    assert.match(callRes.result.content[0].text, /HARNESS_MCP_UNAVAILABLE/);
  } finally {
    await client.close();
  }
});

test('tools/list with no external MCP catalog matches the baseline bytes', async () => {
  const client = startStdioClient({ HARNESS_MCP_ENDPOINT: 'http://127.0.0.1:1/mcp/tool', HARNESS_MCP_TOKEN: 'test' });
  try {
    const baseline = await readFile(new URL('./fixtures/tools-list-no-catalog.json', import.meta.url), 'utf8');
    assert.equal((await client.call('tools/list', {}, { raw: true })) + '\n', baseline.replace(/\r\n/g, '\n'));
  } finally {
    await client.close();
  }
});

test('readonly and disable-subagent env flags filter MCP tool list', () => {
  const ro = harnessToolsForEnv({ HARNESS_READONLY: 'true' }).map((t) => t.name);
  assert.deepEqual(ro, ['read', 'glob', 'grep']);
  const roLogs = harnessToolsForEnv({ HARNESS_READONLY: 'true', HARNESS_SESSION_LOGS: 'true' }).map((t) => t.name);
  assert.deepEqual(roLogs, ['read', 'glob', 'grep', 'session_logs']);
  const withRationale = harnessToolsForEnv({ HARNESS_READONLY: 'true', HARNESS_SESSION_LOGS: 'true', HARNESS_RATIONALE_REQUIRED: 'true' });
  assert.deepEqual(withRationale.map(t => t.name), ['read', 'glob', 'grep', 'session_logs']);
  for (const t of withRationale) assert(t.inputSchema.required.includes('rationale'));
  const noSub = harnessToolsForEnv({ HARNESS_DISABLE_SUBAGENT: 'true' }).map((t) => t.name);
  assert.deepEqual(noSub, ['browser', 'read', 'write', 'edit', 'glob', 'grep', 'bash']);
});

test('tools/list exposes browser plus classic tools when env vars are set and tools/call forwards to loopback', async () => {
  const received = [];
  let releasePending = null;
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    received.push({ token: req.headers['x-harness-mcp-token'], url: req.url, body });

    if (req.headers['x-harness-mcp-token'] !== 'tok-secret-1') {
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: false, output: 'UNAUTHORIZED', is_error: true }));
      return;
    }
    if (body.name === 'write' && body.arguments?.path === 'blocked.txt') {
      // Simulate pending permission wait before returning rejection.
      await new Promise((resolve) => {
        releasePending = resolve;
        setTimeout(resolve, 150);
      });
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: false, output: "PERMISSION_DENIED: 'write' was not approved", is_error: true }));
      return;
    }
    if (body.name === 'read') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, output: '{"content":"hello"}', is_error: false }));
      return;
    }
    res.writeHead(500, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: false, output: 'boom', is_error: true }));
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const endpoint = `http://127.0.0.1:${port}/mcp/tool`;

  const client = startStdioClient({
    HARNESS_MCP_ENDPOINT: endpoint,
    HARNESS_MCP_TOKEN: 'tok-secret-1',
  });

  try {
    const list = await client.call('tools/list');
    const names = list.result.tools.map((t) => t.name);
    assert.deepEqual(names, ['browser', 'read', 'write', 'edit', 'glob', 'grep', 'bash', 'subagent']);

    const readRes = await client.call('tools/call', { name: 'read', arguments: { path: 'a.txt' } });
    assert.equal(readRes.result.isError, false);
    assert.equal(readRes.result.content[0].text, '{"content":"hello"}');

    const deniedRes = await client.call('tools/call', {
      name: 'write',
      arguments: { path: 'blocked.txt', content: 'x' },
    });
    assert.ok(releasePending !== null);
    assert.equal(deniedRes.result.isError, true);
    assert.match(deniedRes.result.content[0].text, /PERMISSION_DENIED/);

    const errRes = await client.call('tools/call', { name: 'bash', arguments: { cmd: 'echo hi' } });
    assert.equal(errRes.result.isError, true);
    assert.match(errRes.result.content[0].text, /MCP_HTTP_500/);

    assert.equal(received.length, 3);
    assert.equal(received[0].token, 'tok-secret-1');
    assert.equal(received[0].url, '/mcp/tool');
    assert.equal(received[0].body.name, 'read');
  } finally {
    await client.close();
    await new Promise((resolve) => server.close(resolve));
  }
});

test('tools/call handles unreachable endpoint cleanly with isError=true', async () => {
  const client = startStdioClient({
    HARNESS_MCP_ENDPOINT: 'http://127.0.0.1:1/mcp/tool',
    HARNESS_MCP_TOKEN: 'tok-x',
  });
  try {
    const res = await client.call('tools/call', { name: 'read', arguments: { path: 'a.txt' } });
    assert.equal(res.result.isError, true);
    assert.match(res.result.content[0].text, /MCP_TRANSPORT_ERROR/);
  } finally {
    await client.close();
  }
});
