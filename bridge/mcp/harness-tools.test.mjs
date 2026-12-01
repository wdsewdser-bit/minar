import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const baseline = JSON.parse(await readFile(new URL('./fixtures/tools-list-no-catalog.json', import.meta.url), 'utf8'));

test('baseline rationale is optional and has no minimum length', () => {
  for (const tool of baseline.result.tools) {
    assert.ok(!tool.inputSchema.required.includes('rationale'));
    assert.equal(tool.inputSchema.properties.rationale?.minLength, undefined);
  }
});

async function catalogServer(handler) {
  const server = http.createServer((req, res) => {
    const { status = 200, body } = handler(req);
    res.writeHead(status, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(body));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return {
    env: { HARNESS_MCP_ENDPOINT: 'http://127.0.0.1:' + server.address().port + '/mcp/tool', HARNESS_MCP_TOKEN: 'test' },
    close: () => new Promise(resolve => server.close(resolve)),
  };
}

const SERVER_PATH = path.resolve(path.dirname(fileURLToPath(import.meta.url)), 'harness-tools.mjs');

function startStdioClient(env = {}) {
  const cleanEnv = { ...process.env };
  delete cleanEnv.HARNESS_MCP_ENDPOINT;
  delete cleanEnv.HARNESS_MCP_TOKEN;
  delete cleanEnv.HARNESS_MCP_CATALOG;
  delete cleanEnv.HARNESS_MCP_SERVER;
  delete cleanEnv.HARNESS_MCP_BUILTINS_ONLY;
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

test('initialize succeeds, but discovery and calls fail when env vars are absent', async () => {
  const client = startStdioClient({});
  try {
    const init = await client.call('initialize', { protocolVersion: '2024-11-05' });
    assert.equal(init.result.protocolVersion, '2024-11-05');
    assert.equal(init.result.serverInfo.name, 'harness-tools');
    client.notify('notifications/initialized');

    const list = await client.call('tools/list');
    assert.equal(list.error.code, -32603);
    assert.match(list.error.message, /HARNESS_MCP_UNAVAILABLE/);
    assert.equal(list.result, undefined);

    const callRes = await client.call('tools/call', { name: 'read', arguments: { path: 'a.txt' } });
    assert.equal(callRes.result.isError, true);
    assert.match(callRes.result.content[0].text, /HARNESS_MCP_UNAVAILABLE/);
  } finally {
    await client.close();
  }
});

test('tools/list with no pinned catalog matches the baseline bytes', async () => {
  const mock = await catalogServer(req => {
    assert.equal(req.method, 'GET');
    assert.equal(req.url, '/mcp/tool');
    assert.equal(req.headers['x-harness-mcp-token'], 'test');
    assert.equal(req.headers['x-harness-mcp-catalog'], undefined);
    return { body: baseline.result };
  });
  const client = startStdioClient(mock.env);
  try {
    assert.equal(await client.call('tools/list', {}, { raw: true }), JSON.stringify(baseline));
  } finally {
    await client.close();
    await mock.close();
  }
});

test('pinned catalog is authoritative, including readonly scope and rationale', async () => {
  const required = {
    ...baseline.result.tools.find(t => t.name === 'read'),
    inputSchema: { type: 'object', properties: { path: {type: 'string'}, rationale: {type: 'string', minLength: 15} }, required: ['path', 'rationale'] },
  };
  const run = { name: 'run_code', description: 'Only h.read is available in this fixture.', inputSchema: {type: 'object', properties: {code: {type: 'string'}}, required: ['code']} };
  const external = { name: 'mcp__fake__echo', description: 'Echo', inputSchema: {type: 'object'} };
  const mock = await catalogServer(req => {
    assert.equal(req.method, 'GET');
    const id = req.headers['x-harness-mcp-catalog'];
    if (id === 'readonly') return { body: { tools: [required, run] } };
    if (id === 'mixed') return { body: { tools: [required, run, external] } };
    if (id === 'invalid') return { body: { tools: {} } };
    return { status: 404, body: {output: 'MCP_CATALOG_NOT_FOUND'} };
  });
  const cases = [
    ['readonly', {HARNESS_READONLY: 'true', HARNESS_RATIONALE_REQUIRED: 'false'}, [required, run]],
    ['mixed', {HARNESS_MCP_BUILTINS_ONLY: 'true'}, [required, run]],
    ['mixed', {HARNESS_MCP_BUILTINS_ONLY: 'true', HARNESS_MCP_SERVER: 'fake'}, [{...external, name: 'echo'}]],
  ];
  try {
    for (const [id, flags, expected] of cases) {
      const client = startStdioClient({...mock.env, ...flags, HARNESS_MCP_CATALOG: id});
      try { assert.deepEqual((await client.call('tools/list')).result.tools, expected); }
      finally { await client.close(); }
    }
    for (const [id, error] of [['missing', /MCP_HTTP_404.*MCP_CATALOG_NOT_FOUND/], ['invalid', /MCP_INVALID_CATALOG/]]) {
      const client = startStdioClient({...mock.env, HARNESS_MCP_CATALOG: id});
      try { assert.match((await client.call('tools/list')).error.message, error); }
      finally { await client.close(); }
    }
  } finally {
    await mock.close();
  }
});

test('tools/list exposes browser plus classic tools when env vars are set and tools/call forwards to loopback', async () => {
  const received = [];
  let releasePending = null;
  const server = http.createServer(async (req, res) => {
    if (req.method === 'GET') {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify(baseline.result));
      return;
    }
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
    assert.deepEqual(names, ['read', 'edit', 'write', 'grep', 'bash', 'subagent', 'glob', 'browser', 'run_code', 'report']);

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
    const list = await client.call('tools/list');
    assert.match(list.error.message, /MCP_TRANSPORT_ERROR/);
    assert.equal(list.result, undefined);
    const res = await client.call('tools/call', { name: 'read', arguments: { path: 'a.txt' } });
    assert.equal(res.result.isError, true);
    assert.match(res.result.content[0].text, /MCP_TRANSPORT_ERROR/);
  } finally {
    await client.close();
  }
});
