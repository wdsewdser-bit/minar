// 闪回双路径回归测试与参数校验（可注入假 SDK / 假 CLI + 脱敏夹具，零真实网络请求）。
// Rewind dual-path regression tests & arg validation (injectable fake SDK/CLI + sanitized fixtures, zero network calls).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { fileURLToPath } from 'node:url';
import { ClaudeBridgeSession, SessionState } from '../session.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SANITIZED_DIR = path.resolve(HERE, '..', 'fixtures', 'sanitized');

function loadSanitizedLines(filename) {
  return fs
    .readFileSync(path.join(SANITIZED_DIR, filename), 'utf8')
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l));
}

function createFakeCliChild(eventsToEmit) {
  const child = new EventEmitter();
  child.stdin = new PassThrough();
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.killed = false;
  child.kill = () => {
    child.killed = true;
    child.emit('close', 0, 'SIGTERM');
  };

  setImmediate(() => {
    for (const ev of eventsToEmit) {
      child.stdout.write(JSON.stringify(ev) + '\n');
    }
    child.stdout.end();
    child.emit('close', 0, null);
  });

  return child;
}

test('rewind_primary_path_uses_agent_sdk_resumeSessionAt_and_forwards_cli_exe', async () => {
  const sdkCalls = [];
  const fixtureEvents = loadSanitizedLines('10-rw-rewound.jsonl');
  const cliSpawnCalls = [];

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    cliExecutable: 'C:/fake/claude.exe',
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: true, version: '0.3.325', resume_session_at_supported: true, error: null },
      cli: { available: true, version: '2.1.319', resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: 'sdk',
      can_tail_strip_thinking: true,
      warnings: [],
    }),
    sdkQuery: ({ prompt, options }) => {
      sdkCalls.push({ prompt, options });
      return (async function* () {
        for (const ev of fixtureEvents) yield ev;
      })();
    },
    cliSpawn: (...args) => {
      cliSpawnCalls.push(args);
      return createFakeCliChild(fixtureEvents);
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, true);
  assert.equal(initRes.preferred_transport, 'sdk');

  const turn = await session.sendTurn({
    prompt: 'What was the code word?',
    session_id: 'sess-rw-1',
    resume_session_at: 'anchor-uuid-t1',
    resume_drops_turn: 'drop-turn-t2',
  });
  const summary = await turn.completion;

  assert.equal(turn.transport, 'sdk');
  assert.equal(turn.rewind_used, true);
  assert.equal(sdkCalls.length, 1);
  assert.equal(cliSpawnCalls.length, 0);
  assert.equal(sdkCalls[0].options.resume, 'sess-rw-1');
  assert.equal(sdkCalls[0].options.resumeSessionAt, 'anchor-uuid-t1');
  assert.equal(sdkCalls[0].options.resumeDropsTurn, 'drop-turn-t2');
  assert.equal(sdkCalls[0].options.pathToClaudeCodeExecutable, 'C:/fake/claude.exe');
  assert.equal(summary.is_error, false);
  assert.equal(session.state, SessionState.IDLE);
  await session.stop();
});

test('rewind_fallback_path_uses_cli_resume_session_at_when_sdk_unavailable', async () => {
  const emittedEvents = [];
  const cliCalls = [];
  const fixtureEvents = loadSanitizedLines('10-rw-rewound.jsonl');

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    emitEvent: (ev) => emittedEvents.push(ev),
    sdkModuleLoader: async () => {
      throw new Error('SDK missing');
    },
    cliRunner: async (_exe, args) => {
      if (args.includes('--version')) return { code: 0, stdout: '2.1.319', stderr: '' };
      return { code: 1, stdout: '', stderr: 'Error: --resume-session-at requires --resume' };
    },
    cliSpawn: (exe, args) => {
      cliCalls.push({ exe, args });
      return createFakeCliChild(fixtureEvents);
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, true);
  assert.equal(initRes.preferred_transport, 'cli');
  assert.ok(emittedEvents.some((e) => e.event === 'warning' && e.data.code === 'SDK_UNAVAILABLE_OR_NO_REWIND'));

  const turn = await session.sendTurn({
    prompt: 'What was the code word?',
    session_id: 'sess-rw-2',
    resume_session_at: 'anchor-uuid-t2',
  });
  const summary = await turn.completion;

  assert.equal(turn.transport, 'cli');
  assert.equal(cliCalls.length, 1);
  const args = cliCalls[0].args;
  assert.equal(args[args.indexOf('--resume') + 1], 'sess-rw-2');
  assert.equal(args[args.indexOf('--resume-session-at') + 1], 'anchor-uuid-t2');
  assert.equal(summary.is_error, false);
  await session.stop();
});

test('rewind_both_unavailable_degrades_with_warning_and_rejects_missing_session_id', async () => {
  const emittedEvents = [];

  const session = new ClaudeBridgeSession({
    cwd: HERE,
    emitEvent: (ev) => emittedEvents.push(ev),
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({ available: true, version: '0.1.0', resume_session_at_supported: false, error: 'unsupported' }),
    cliRunner: async (_exe, args) => {
      if (args.includes('--version')) return { code: 0, stdout: '1.0.0', stderr: '' };
      return { code: 1, stdout: '', stderr: "error: unknown option '--resume-session-at'" };
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.capabilities.rewind_available, false);
  assert.ok(emittedEvents.some((e) => e.event === 'warning' && e.data.code === 'REWIND_UNAVAILABLE_DEGRADED'));

  // 缺 session_id 必须拒绝
  await assert.rejects(
    () => session.sendTurn({ prompt: 'rewind no sid', resume_session_at: 'anchor-1' }),
    (err) => err.code === 'INVALID_ARGUMENT'
  );

  // rewind_available=false 时带 session_id 也必须拒绝
  await assert.rejects(
    () => session.sendTurn({ prompt: 'rewind attempt', session_id: 'sess-rw-3', resume_session_at: 'anchor-uuid-t3' }),
    (err) => err.code === 'REWIND_UNAVAILABLE'
  );
  assert.equal(session.state, SessionState.IDLE);
  await session.stop();
});
