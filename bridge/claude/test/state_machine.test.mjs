// 测试严格 8 态状态机转换与单读取器约束 / Test strict 8-state FSM transitions & single-reader guard.
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ALLOWED_TRANSITIONS,
  ClaudeBridgeSession,
  InvalidStateTransitionError,
  SessionState,
} from '../session.mjs';

test('state_machine_legal_8_state_lifecycle_and_tool_loop', () => {
  const events = [];
  const s = new ClaudeBridgeSession({ emitEvent: (e) => events.push(e) });
  assert.equal(s.state, SessionState.CLOSED);

  s.transition(SessionState.STARTING, 'boot');
  s.transition(SessionState.IDLE, 'ready');
  s.transition(SessionState.REQUESTING, 'turn_1');
  s.transition(SessionState.GATED, 'tool_call');
  s.transition(SessionState.REQUESTING, 'tool_result');
  s.transition(SessionState.DRAINING, 'result');
  s.transition(SessionState.IDLE, 'drained');
  s.transition(SessionState.STOPPING, 'shutdown');
  s.transition(SessionState.CLOSED, 'done');

  assert.equal(s.state, SessionState.CLOSED);
  const changed = events.filter((e) => e.event === 'state_changed').map((e) => `${e.data.from}->${e.data.to}`);
  assert.deepEqual(changed, [
    'Closed->Starting',
    'Starting->Idle',
    'Idle->Requesting',
    'Requesting->Gated',
    'Gated->Requesting',
    'Requesting->Draining',
    'Draining->Idle',
    'Idle->Stopping',
    'Stopping->Closed',
  ]);
});

test('state_machine_rejects_illegal_transitions_without_silence', () => {
  const errors = [];
  const s = new ClaudeBridgeSession({
    emitEvent: (e) => {
      if (e.event === 'error') errors.push(e);
    },
  });

  const illegalPairs = [
    [SessionState.CLOSED, SessionState.IDLE],
    [SessionState.CLOSED, SessionState.REQUESTING],
    [SessionState.IDLE, SessionState.GATED],
    [SessionState.IDLE, SessionState.CLOSED],
    [SessionState.GATED, SessionState.IDLE],
    [SessionState.REQUESTING, SessionState.IDLE],
    [SessionState.FAILED, SessionState.IDLE],
    [SessionState.UNCERTAIN, SessionState.REQUESTING],
  ];

  for (const [from, to] of illegalPairs) {
    assert.ok(!ALLOWED_TRANSITIONS[from].includes(to), `expected ${from}->${to} illegal`);
  }

  // Closed -> Requesting must throw & emit error
  assert.throws(
    () => s.transition(SessionState.REQUESTING, 'bad'),
    (err) => err instanceof InvalidStateTransitionError && err.code === 'INVALID_STATE_TRANSITION'
  );
  assert.equal(s.state, SessionState.CLOSED);
  assert.equal(errors.length, 1);
  assert.equal(errors[0].data.code, 'INVALID_STATE_TRANSITION');

  // Idle -> Gated must throw
  s.transition(SessionState.STARTING, 'ok');
  s.transition(SessionState.IDLE, 'ok');
  assert.throws(
    () => s.transition(SessionState.GATED, 'skip_requesting'),
    (err) => err.code === 'INVALID_STATE_TRANSITION'
  );
  assert.equal(s.state, SessionState.IDLE);

  // Gated -> Idle skipping Draining must throw
  s.transition(SessionState.REQUESTING, 'req');
  s.transition(SessionState.GATED, 'gate');
  assert.throws(
    () => s.transition(SessionState.IDLE, 'skip_draining'),
    (err) => err.code === 'INVALID_STATE_TRANSITION'
  );
  assert.equal(s.state, SessionState.GATED);

  // Fault terminal state Uncertain cannot auto-retry to Requesting or Idle
  s.transition(SessionState.UNCERTAIN, 'crash');
  assert.throws(() => s.transition(SessionState.REQUESTING, 'retry'), InvalidStateTransitionError);
  assert.throws(() => s.transition(SessionState.IDLE, 'recover'), InvalidStateTransitionError);
  assert.equal(s.state, SessionState.UNCERTAIN);
});

test('state_machine_enforces_single_reader_against_concurrent_turns', async () => {
  let releaseTurn;
  const gatePromise = new Promise((r) => {
    releaseTurn = r;
  });

  const s = new ClaudeBridgeSession({
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: true, version: '0.3.325', resume_session_at_supported: true, error: null },
      cli: { available: true, version: '2.1.319', resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: 'sdk',
      can_tail_strip_thinking: true,
      warnings: [],
    }),
    sdkQuery: () =>
      (async function* () {
        yield { type: 'system', subtype: 'init', session_id: 'sess-1' };
        await gatePromise;
        yield { type: 'result', subtype: 'success', session_id: 'sess-1', result: 'ok', is_error: false };
      })(),
  });

  await s.initialize();
  const t1 = await s.sendTurn({ prompt: 'hello' });
  await assert.rejects(
    () => s.sendTurn({ prompt: 'concurrent' }),
    (err) => err.code === 'READER_ALREADY_ACTIVE'
  );
  releaseTurn();
  await t1.completion;
  assert.equal(s.state, SessionState.IDLE);
  await s.stop();
});
