// W13b: public checkpoint UUIDs must be executable, but never cross a process/session whitelist.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { ClaudeBridgeSession } from '../session.mjs';

const events = fs.readFileSync(new URL('../fixtures/sanitized/12-tt-t1-tool.jsonl', import.meta.url), 'utf8')
  .split(/\r?\n/).filter(Boolean).map(JSON.parse);

function makeSession(calls) {
  return new ClaudeBridgeSession({
    selfCheckFn: async () => ({
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false }, rewind_available: true, preferred_transport: 'sdk',
      can_tail_strip_thinking: false, warnings: [],
    }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () { for (const event of events) yield event; })();
    },
  });
}

test('intermediate_closed_anchor_is_executable_but_open_tool_and_new_process_are_rejected', async () => {
  const calls = [];
  const session = makeSession(calls);
  const rebuilt = makeSession([]);
  try {
    await session.initialize();
    const seed = await session.sendTurn({ prompt: 'seed' });
    const summary = await seed.completion;
    const closed = summary.assistant_uuids.filter((u) => u.tool_closed);
    const intermediate = closed.find((u) => u.uuid !== summary.safe_rewind_anchor);
    assert.ok(intermediate, 'fixture must have a non-final closed checkpoint');
    const open = summary.assistant_uuids.find((u) => !u.tool_closed);
    assert.ok(open);
    await assert.rejects(() => session.sendTurn({ prompt: 'unsafe', session_id: summary.session_id,
      resume_session_at: open.uuid }), (e) => e.code === 'UNSAFE_REWIND_ANCHOR');
    assert.equal(calls.length, 1, 'rejected rewind must not start an SDK query');
    const rewind = await session.sendTurn({ prompt: 'rewind intermediate', session_id: summary.session_id,
      resume_session_at: intermediate.uuid });
    await rewind.completion;
    assert.equal(calls.at(-1).resumeSessionAt, intermediate.uuid);
    await rebuilt.initialize({ session_id: summary.session_id });
    await assert.rejects(() => rebuilt.sendTurn({ prompt: 'stale', session_id: summary.session_id,
      resume_session_at: intermediate.uuid }), (e) => e.code === 'UNSAFE_REWIND_ANCHOR');
  } finally {
    await session.stop();
    await rebuilt.stop();
  }
});

test('assistant_without_uuid_does_not_fault_and_late_session_id_registers_all_closed_anchors', async () => {
  const calls = [];
  const session = new ClaudeBridgeSession({
    selfCheckFn: async () => ({ sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false }, rewind_available: true, preferred_transport: 'sdk', warnings: [] }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () {
        yield { type: 'assistant', message: { content: [{ type: 'text', text: 'no uuid' }] } };
        yield { type: 'assistant', uuid: 'early', message: { content: [{ type: 'text', text: 'early' }] } };
        yield { type: 'assistant', uuid: 'final', message: { content: [{ type: 'text', text: 'final' }] } };
        yield { type: 'result', session_id: 'late-session', is_error: false, result: 'done' };
      })();
    },
  });
  try {
    await session.initialize();
    await (await session.sendTurn({ prompt: 'seed' })).completion;
    await assert.rejects(() => session.sendTurn({ prompt: 'bad', session_id: 'late-session',
      resume_session_at: 'unknown' }), (e) => e.code === 'UNSAFE_REWIND_ANCHOR');
    await (await session.sendTurn({ prompt: 'early checkpoint', session_id: 'late-session',
      resume_session_at: 'early' })).completion;
    assert.equal(calls.at(-1).resumeSessionAt, 'early');
  } finally { await session.stop(); }
});


test('tail_strip_cannot_delete_published_intermediate_thinking_anchor', async () => {
  const { stripTailFromEntries } = await import('../jsonl_strip.mjs');
  const transcript = [
    { type: 'user', uuid: 'user', message: { role: 'user', content: 'hello' } },
    { type: 'assistant', uuid: 'early-thinking', parentUuid: 'user', message: { content: [{ type: 'thinking', thinking: 'thought' }] } },
    { type: 'assistant', uuid: 'last-text', parentUuid: 'early-thinking', message: { content: [{ type: 'text', text: 'done' }] } },
  ];
  assert.ok(stripTailFromEntries(transcript).droppedUuids.has('early-thinking'), 'fixture exercises a deletable checkpoint');
  let stripped;
  const session = new ClaudeBridgeSession({
    enableThinkingTailStrip: true,
    selfCheckFn: async () => ({ sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false }, rewind_available: true, preferred_transport: 'sdk', can_tail_strip_thinking: true, warnings: [] }),
    sdkQuery: () => (async function* () {
      yield { type: 'system', subtype: 'init', session_id: 'thinking-session' };
      for (const entry of transcript) yield entry;
      yield { type: 'result', session_id: 'thinking-session', is_error: false, result: 'done' };
    })(),
    stripTailFn: (_file, options) => (stripped = stripTailFromEntries(transcript, options)),
  });
  try {
    await session.initialize();
    await (await session.sendTurn({ prompt: 'seed' })).completion;
    session.stripTail({ transcript_path: 'offline.jsonl' });
    assert.ok(stripped.entries.some((e) => e.uuid === 'early-thinking'));
    assert.ok(!stripped.droppedUuids.has('early-thinking'));
    await assert.rejects(() => session.sendTurn({ prompt: 'bad', session_id: 'thinking-session',
      resume_session_at: 'unknown' }), (e) => e.code === 'UNSAFE_REWIND_ANCHOR');
    await (await session.sendTurn({ prompt: 'rewind protected', session_id: 'thinking-session',
      resume_session_at: 'early-thinking' })).completion;
  } finally { await session.stop(); }
});

