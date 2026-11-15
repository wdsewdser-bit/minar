// 私有 stdio JSON 行协议、非阻塞唯一读取器（Gate 期间 steer/interrupt/ping）与子进程集成测试。
// Private stdio JSON-line protocol, non-blocking single reader (steer/interrupt/ping while Gated), and subprocess tests.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { PassThrough } from 'node:stream';
import { fileURLToPath } from 'node:url';
import { createBridgeServer } from '../main.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SANITIZED_DIR = path.resolve(HERE, '..', 'fixtures', 'sanitized');

function loadFixture(name) {
  return fs
    .readFileSync(path.join(SANITIZED_DIR, name), 'utf8')
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l));
}

function attachLineCollector(stream) {
  const messages = [];
  const waiters = [];
  let buf = '';
  stream.on('data', (chunk) => {
    buf += String(chunk);
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      const obj = JSON.parse(line);
      messages.push(obj);
      for (let i = waiters.length - 1; i >= 0; i--) {
        if (waiters[i].pred(obj)) {
          const w = waiters.splice(i, 1)[0];
          w.resolve(obj);
        }
      }
    }
  });
  return {
    messages,
    waitFor(pred, timeoutMs = 3000) {
      const existing = messages.find(pred);
      if (existing) return Promise.resolve(existing);
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          reject(new Error(`Timed out waiting for protocol frame (${messages.length} received)`));
        }, timeoutMs);
        waiters.push({
          pred,
          resolve: (obj) => {
            clearTimeout(timer);
            resolve(obj);
          },
        });
      });
    },
  };
}

test('protocol_single_reader_nonblocking_steer_and_interrupt_during_gate', async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const collector = attachLineCollector(stdout);

  const gateSteerFixture = loadFixture('08-gate-steer.jsonl');
  const capturedSteerTexts = [];
  let interrupted = false;

  const server = createBridgeServer({
    stdin,
    stdout,
    stderr,
    sessionOptions: {
      cwd: HERE,
      selfCheckFn: async () => ({
        checked_at: Date.now(),
        sdk: { available: true, version: '0.3.325', resume_session_at_supported: true, error: null },
        cli: { available: true, version: '2.1.319', resume_session_at_supported: true, error: null },
        rewind_available: true,
        preferred_transport: 'sdk',
        can_tail_strip_thinking: true,
        warnings: [],
      }),
      sdkQuery: ({ prompt }) => {
        // 消费流式输入队列（包括初始提示与 steer 消息）
        const readLoop = (async () => {
          for await (const msg of prompt) {
            if (msg?.message?.content && msg.message.content !== 'Run gate tool') {
              capturedSteerTexts.push(msg.message.content);
            }
          }
        })();

        let notifyAbort;
        const abortPromise = new Promise((r) => {
          notifyAbort = r;
        });

        const gen = (async function* () {
          // 发出 init 与 tool_use（进入 Gated）
          yield gateSteerFixture[0];
          yield gateSteerFixture[1];
          await abortPromise;
          // 发出 tool_result 与最终 result
          yield gateSteerFixture[3];
          yield gateSteerFixture[9];
          await readLoop;
        })();

        gen.interrupt = async () => {
          interrupted = true;
          notifyAbort();
          return { still_queued: [] };
        };
        gen.close = () => {
          notifyAbort();
        };
        return gen;
      },
    },
  });

  const send = (obj) => stdin.write(JSON.stringify(obj) + '\n');

  // 1. initialize
  send({ id: 'init-1', op: 'initialize', params: {} });
  const initResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'init-1');
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, 'Idle');

  // 2. 非法 JSON 不崩溃 / Malformed JSON returns INVALID_JSON without crashing
  stdin.write('{not-valid-json\n');
  const badResp = await collector.waitFor((m) => m.type === 'response' && m.ok === false && m.error.code === 'INVALID_JSON');
  assert.equal(badResp.ok, false);

  // 3. 启动回合并在 Gated 期间发 ping / status / steer / interrupt
  send({ id: 'turn-1', op: 'send_turn', params: { prompt: 'Run gate tool' } });
  const turnAck = await collector.waitFor((m) => m.type === 'response' && m.id === 'turn-1');
  assert.equal(turnAck.ok, true);
  assert.equal(turnAck.result.accepted, true);

  await collector.waitFor((m) => m.type === 'event' && m.event === 'state_changed' && m.data.to === 'Gated');

  // Gated 期间控制面完全不阻塞
  send({ id: 'ping-gate', op: 'ping' });
  const pingResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'ping-gate');
  assert.equal(pingResp.ok, true);
  assert.equal(pingResp.result.state, 'Gated');

  send({ id: 'steer-1', op: 'steer', params: { content: 'Also check X' } });
  const steerResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'steer-1');
  assert.equal(steerResp.ok, true);
  assert.equal(steerResp.result.queued, true);

  send({ id: 'int-1', op: 'interrupt', params: { reason: 'test_interrupt' } });
  const intResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'int-1');
  assert.equal(intResp.ok, true);
  assert.equal(interrupted, true);

  await collector.waitFor((m) => m.type === 'event' && m.event === 'turn_completed');
  await collector.waitFor((m) => m.type === 'event' && m.event === 'state_changed' && m.data.to === 'Idle');
  assert.deepEqual(capturedSteerTexts, ['Also check X']);

  // 4. shutdown
  send({ id: 'bye', op: 'shutdown' });
  const byeResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'bye');
  assert.equal(byeResp.result.state, 'Closed');
  server.cleanup();
});

test('protocol_real_subprocess_main_mjs_ping_initialize_status_shutdown', async (t) => {
  const tempWork = fs.mkdtempSync(path.join(os.tmpdir(), 'hbridge-proc-'));
  t.after(() => fs.rmSync(tempWork, { recursive: true, force: true }));

  const mainPath = path.resolve(HERE, '..', 'main.mjs');
  const child = spawn(process.execPath, [mainPath], {
    cwd: tempWork,
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  });
  const collector = attachLineCollector(child.stdout);

  child.stdin.write(JSON.stringify({ id: 'p1', op: 'ping' }) + '\n');
  const p1 = await collector.waitFor((m) => m.type === 'response' && m.id === 'p1', 8000);
  assert.equal(p1.ok, true);
  assert.equal(p1.result.state, 'Closed');

  // 真实运行 initialize 启动自检（只探测本机 CLI 版本/参数与 SDK 加载，零网络请求、不碰 ~/.claude）
  child.stdin.write(JSON.stringify({ id: 'init', op: 'initialize', params: { cwd: tempWork } }) + '\n');
  const initResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'init', 15000);
  assert.equal(initResp.ok, true);
  assert.equal(initResp.result.state, 'Idle');
  assert.equal(typeof initResp.result.capabilities.rewind_available, 'boolean');

  child.stdin.write(JSON.stringify({ id: 'st', op: 'status' }) + '\n');
  const stResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'st', 5000);
  assert.equal(stResp.result.state, 'Idle');

  child.stdin.write(JSON.stringify({ id: 'sd', op: 'shutdown' }) + '\n');
  const sdResp = await collector.waitFor((m) => m.type === 'response' && m.id === 'sd', 5000);
  assert.equal(sdResp.result.state, 'Closed');

  const exitCode = await new Promise((resolve) => child.on('close', resolve));
  assert.equal(exitCode, 0);
});
