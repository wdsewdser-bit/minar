// A fake public app-server. It cannot open a network connection or run tools.
import assert from 'node:assert/strict';
import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const [mode, audit, ...args] = process.argv.slice(2);
assert.deepEqual(args.slice(-3), ['app-server', '--listen', 'stdio://']);
assert.ok(process.env.CODEX_HOME);
assert.equal(process.env.OPENAI_API_KEY, undefined);
const MODEL = 'gpt-6.3-astra';
const threadId = 'fixture-thread';
const turnId = 'fixture-turn';
const turn = status => ({ id: turnId, status, items: [] });
const write = message => process.stdout.write(JSON.stringify(message) + '\n');
const note = (method, params) => write({ method, params });
const done = status => note('turn/completed', { threadId, turn: turn(status) });
const delta = (id, text) => note('item/agentMessage/delta', { threadId: id, turnId, itemId: 'message-1', delta: text });
let initialized = false;
let turnRequest;

for await (const line of createInterface({ input: process.stdin })) {
  const req = JSON.parse(line);
  appendFileSync(audit, JSON.stringify(req) + '\n');
  const p = req.params;
  const reply = result => write({ id: req.id, result });
  if (req.method === 'initialize') {
    assert.equal(p.clientInfo.name, 'minar');
    assert.equal(p.capabilities.experimentalApi, true);
    assert.equal(p.capabilities.requestAttestation, false);
    reply({ userAgent: 'fake-codex/0.177.1', codexHome: 'not-for-display' });
    continue;
  }
  if (req.method === 'initialized') { initialized = true; continue; }
  assert.ok(initialized);
  if (req.method === 'modelProvider/list') {
    reply({ defaultProviderId: 'openai', data: [{ id: 'openai', settings: { type: 'openai' },
      baseUrl: mode === 'gateway' ? 'https://example.invalid' : null }] });
  } else if (req.method === 'account/read') {
    assert.equal(p.refreshToken, false);
    reply({ requiresOpenaiAuth: true, account: { type: mode === 'api-key' ? 'apiKey' : 'chatgpt',
      email: 'dummy-identity@example.invalid' } });
  } else if (req.method === 'model/list') {
    assert.equal(p.modelProvider, 'openai');
    assert.equal(p.includeHidden, false);
    if (mode === 'paginate' && !p.cursor) {
      reply({ data: [], nextCursor: 'second' });
    } else {
      reply({ data: [
        { model: 'gpt-6.2-astra', hidden: false, supportedReasoningEfforts: [{ reasoningEffort: 'persistent' }] },
        { model: MODEL, hidden: mode === 'hidden', supportedReasoningEfforts:
          [{ reasoningEffort: mode === 'unsupported' ? 'max' : 'persistent' }] },
      ], nextCursor: null });
    }
  } else if (req.method === 'thread/start' || req.method === 'thread/resume') {
    assert.equal(p.model, MODEL);
    assert.equal(p.modelProvider, 'openai');
    assert.equal(p.serviceTier, 'default');
    assert.equal(p.sandbox, 'read-only');
    assert.equal(p.approvalPolicy, 'never');
    assert.equal(p.config.model_reasoning_effort, 'persistent');
    if (req.method === 'thread/resume') {
      assert.equal(p.threadId, threadId);
      assert.equal(p.excludeTurns, true);
    }
    reply({ thread: { id: threadId, status: { type: mode === 'active' ? 'active' : 'idle' } },
      model: MODEL, modelProvider: 'openai', serviceTier: 'default',
      reasoningEffort: mode === 'different-effort' ? 'max' : 'persistent', approvalPolicy: 'never',
      sandbox: { type: 'readOnly', networkAccess: mode === 'unsafe-sandbox' } });
  } else if (req.method === 'turn/start') {
    assert.equal(turnRequest, undefined, 'must never submit a second turn');
    turnRequest = req;
    assert.equal(p.threadId, threadId);
    assert.deepEqual(p.input, [{ type: 'text', text: 'fixture prompt', text_elements: [] }]);
    assert.equal(p.model, MODEL);
    assert.equal(p.effort, 'persistent');
    assert.equal(p.serviceTierForTurn, 'default');
    assert.equal(p.approvalPolicy, 'never');
    assert.deepEqual(p.sandboxPolicy, { type: 'readOnly', networkAccess: false });
    assert.deepEqual(p.environments, []);
    if (mode === 'loss') {
      reply({ turn: turn('inProgress') });
      process.stdin.destroy();
      process.stdout.end();
      break;
    }
    if (mode === 'cancel' || mode === 'cancel-unconfirmed' || mode === 'reroute') {
      reply({ turn: turn('inProgress') });
      if (mode === 'reroute') {
        note('model/rerouted', { threadId, turnId, fromModel: MODEL, toModel: 'gpt-6.2-astra', reason: 'test' });
        delta(threadId, 'do not display this fallback text');
      }
    } else {
      write({ id: 'server-approval', method: 'item/fileChange/requestApproval', params: { threadId, turnId } });
    }
  } else if (req.id === 'server-approval') {
    assert.equal(req.error?.code, -32601);
    delta('some-other-thread', 'wrong thread text');
    delta(threadId, 'fixture answer');
    done('completed');
    // Events before the turn/start result exercise the same receive queue used live.
    write({ id: turnRequest.id, result: { turn: turn('inProgress') } });
  } else if (req.method === 'turn/interrupt') {
    assert.deepEqual(p, { threadId, turnId });
    if (mode === 'reroute' || mode === 'cancel') done('interrupted');
    reply({});
  } else {
    throw new Error('Unexpected fixture message');
  }
}
