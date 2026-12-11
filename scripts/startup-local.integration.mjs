// Build harness-cli, then: MINAR_FIXTURE_HARNESS=/path/to/harness node --test scripts/startup-local.integration.mjs
// Synthetic loopback only. No account, real credentials, or model calls are used.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

const exe = process.env.MINAR_FIXTURE_HARNESS;
const needsBinary = !exe && 'set MINAR_FIXTURE_HARNESS to the locally built binary';
async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}
async function waitFor(check, message, ms = 6_000) {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    const value = await check();
    if (value) return value;
    await delay(10);
  }
  throw new Error(message);
}
const reply = (res, status, content, type = 'application/json') =>
  res.writeHead(status, { 'Content-Type': type, Connection: 'close' }).end(content);
const command = id => ({ id, created_at_ms: Date.now() });

async function launch(t, providers, tiers, prepare = () => {}) {
  const root = mkdtempSync(join(tmpdir(), 'minar-start-local-'));
  const data = join(root, 'data');
  mkdirSync(data);
  writeFileSync(join(root, 'config.json'), JSON.stringify({ schema_version: 20, providers, tiers }));
  prepare(root, data);
  const pick = createServer();
  const port = await listen(pick);
  await new Promise(done => pick.close(done));
  const child = spawn(resolve(exe), ['serve', '--port', String(port), '--auth-dir', root, '--data-dir', data, '--no-open'], {
    cwd: root, windowsHide: true,
    env: { SystemRoot: process.env.SystemRoot ?? '', PATH: process.env.PATH ?? '',
      HOME: root, USERPROFILE: root, CODEX_HOME: root, TEMP: root, TMPDIR: root,
      XDG_CONFIG_HOME: root, NO_PROXY: '127.0.0.1', MINAR_FAKE_PROVIDER_KEY: 'fixture-only' },
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  const exited = once(child, 'exit');
  let log = '';
  child.stderr.on('data', line => { log += line; });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await exited;
    rmSync(root, { recursive: true, force: true });
  });
  return { child, exited, root, log: () => log, url: 'http://127.0.0.1:' + port };
}
async function health(url) {
  try {
    const response = await fetch(url + '/healthz', { signal: AbortSignal.timeout(400) });
    return response.ok ? await response.json() : null;
  } catch { return null; }
}
async function connect(t, instance) {
  const key = readFileSync(join(instance.root, 'auth.key'), 'utf8').trim();
  const address = instance.url.replace('http:', 'ws:') + '/rpc';
  const ws = new WebSocket(address, { protocols: ['harness.rpc.v1'], headers: { Authorization: 'Bearer ' + key } });
  t.after(() => ws.close());
  await once(ws, 'open');
  let id = 0;
  const rpc = (method, params = {}) => new Promise((resolve, reject) => {
    const request = String(++id);
    const onMessage = ({ data }) => {
      const result = JSON.parse(data);
      if (result.id !== request) return;
      clearTimeout(timer);
      ws.removeEventListener('message', onMessage);
      if (result.error) reject(new Error(method + ': ' + JSON.stringify(result.error)));
      else resolve(result.result);
    };
    const timer = setTimeout(() => { ws.removeEventListener('message', onMessage); reject(new Error(method + ' timed out')); }, 3_000);
    ws.addEventListener('message', onMessage);
    ws.send(JSON.stringify({ id: request, jsonrpc: '2.0', method, params }));
  });
  await rpc('initialize', { client: { name: 'startup-fixture', version: '1' },
    protocol: { major: 1, min_minor: 0, max_minor: 0 }, client_instance_id: 'startup-fixture' });
  return rpc;
}
const target = id => ({ provider_id: id, model_id: 'gpt-4o', default_thinking: 'off' });
const tiers = {
  low: { primary: target('slow'), fallback: target('fast') },
  med: { primary: target('fast'), fallback: null },
  high: { primary: target('fast'), fallback: null },
  xhigh: { primary: target('fast'), fallback: null },
};

test('local history comes up with a held catalog; an interrupted selected turn never dispatches', { skip: needsBinary, timeout: 22_000 }, async t => {
  const requests = [];
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const fake = createServer(async (req, res) => {
    requests.push(req.method + ' ' + req.url);
    if (req.url === '/slow/v1/models') {
      await held;
      reply(res, 401, '{}');
    } else if (req.url === '/fast/v1/models') {
      reply(res, 200, '{"data":[{"id":"gpt-4o"}]}');
    } else if (req.url === '/fast/v1/chat/completions') {
      for await (const _ of req) {}
      reply(res, 200, 'data: {"choices":[{"index":0,"delta":{"content":"fixture reply"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n', 'text/event-stream');
    } else {
      reply(res, 404, '{}');
    }
  });
  const providerPort = await listen(fake);
  t.after(() => { release(); fake.closeAllConnections(); fake.close(); });
  const providers = ['fast', 'slow'].map(id => ({
    id, kind: 'chat_completions', base_url: `http://127.0.0.1:${providerPort}/${id}/v1`,
    api_key_env: 'MINAR_FAKE_PROVIDER_KEY', models: ['gpt-4o'],
  }));
  const instance = await launch(t, providers, tiers);
  await waitFor(() => requests.includes('GET /slow/v1/models'), 'slow check never arrived');
  await waitFor(async () => {
    assert.equal(instance.child.exitCode, null, instance.log());
    return health(instance.url);
  }, 'local listener waited for the held catalog');
  const rpc = await connect(t, instance);
  assert.deepEqual((await rpc('session.list')).items, []);
  const checkState = async id => (await rpc('provider.list')).items.find(p => p.provider_id === id);
  assert.equal((await checkState('slow')).conversation_status, 'checking');
  assert.equal((await checkState('slow')).checked_at_ms, null);
  await waitFor(async () => (await checkState('fast')).available, 'fast catalog not published');
  assert.equal(requests.filter(x => x.startsWith('POST ')).length, 0);

  const makeSession = baseline_tier => rpc('session.create', {
    workspace_path: instance.root, baseline_tier, title: 'Startup fixture', command: command('create-' + baseline_tier),
  });
  const send = session_id => rpc('turn.send', { session_id,
    content: [{ type: 'text', text: 'fixture' }], skip_prefetch: true, command: command('send-' + session_id) });
  const slow = (await makeSession('low')).session_id;
  await send(slow);
  let attempt = 0;
  await waitFor(async () => (await rpc('turn.interrupt', { session_id: slow, run_id: slow + '-run-1',
    command: command('interrupt-' + (++attempt)) })).status === 'requested', 'a held selected turn could not be cancelled');
  const fast = (await makeSession('med')).session_id;
  await send(fast);
  await waitFor(() => requests.includes('POST /fast/v1/chat/completions'), 'another route waited on the slow provider');
  release();
  await waitFor(async () => (await checkState('slow')).conversation_status === 'unavailable', 'slow result never published');
  await delay(150);
  assert.deepEqual(requests.filter(x => x.startsWith('POST ')), ['POST /fast/v1/chat/completions']);
  assert.equal(requests.filter(x => x === 'GET /slow/v1/models').length, 1);
  assert.equal((await rpc('session.list')).items.length, 2);
});

test('cold readiness still fails closed on a damaged store or bad local key', { skip: needsBinary, timeout: 14_000 }, async t => {
  for (const [name, prepare] of [
    ['store', (_, data) => writeFileSync(join(data, 'database.sqlite'), 'not a SQLite database')],
    ['auth', root => writeFileSync(join(root, 'auth.key'), 'invalid')],
  ]) {
    const instance = await launch(t, [], tiers, prepare);
    const [code] = await instance.exited;
    assert.notEqual(code, 0, name);
    assert.equal(await health(instance.url), null, name);
  }
});
