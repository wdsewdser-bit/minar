// W13b: public checkpoint UUIDs must be executable, but never cross a process/session whitelist.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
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
    const closed = summary.assistant_uuids.filter((u) => u.rewind_safe);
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


test('split_fixture_thinking_is_stripped_and_all_public_anchors_remain_executable', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'harness-w13b-split-'));
  const file = path.join(dir, 'transcript.jsonl');
  // The sanitized capture is stream-json rather than an on-disk transcript. Retain
  // its actual per-message layout/UUIDs, adding the user boundary and parent chain.
  const transcript = [{ type: 'user', uuid: 'initial-user', message: { role: 'user', content: 'run tool' } }];
  for (const event of events.filter((e) => e.type === 'assistant' || e.type === 'user')) {
    transcript.push({ ...event, parentUuid: transcript.at(-1).uuid });
  }
  fs.writeFileSync(file, transcript.map(JSON.stringify).join('\n') + '\n');
  const calls = [];
  const emitted = [];
  const session = new ClaudeBridgeSession({
    enableThinkingTailStrip: true,
    emitEvent: (event) => emitted.push(event),
    selfCheckFn: async () => ({ sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false }, rewind_available: true, preferred_transport: 'sdk', can_tail_strip_thinking: true, warnings: [] }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () { for (const event of events) yield event; })();
    },
  });
  try {
    await session.initialize();
    const summary = await (await session.sendTurn({ prompt: 'seed' })).completion;
    const anchors = summary.assistant_uuids.filter((u) => u.rewind_safe).map((u) => u.uuid);
    assert.deepEqual(anchors, ['a4c863c7-1574-4b0a-a7ee-38653a2dc1a6', '794f9bef-3486-4eed-be38-fc153b679671']);
    const thinking = transcript.filter((e) => e.type === 'assistant' && e.message.content.every((c) =>
      c.type === 'thinking' || c.type === 'redacted_thinking'));
    assert.equal(thinking.length, 2, 'fixture must retain both separate thinking entries');
    const result = session.stripTail({ transcript_path: file });
    assert.equal(result.changed, true);
    assert.equal(result.strippedBlocks, 2);
    assert.equal(result.droppedEntries, 2);
    const remaining = fs.readFileSync(file, 'utf8').trim().split(/\r?\n/).map(JSON.parse);
    assert.ok(!remaining.some((e) => thinking.some((t) => t.uuid === e.uuid)));
    for (const uuid of anchors) assert.ok(remaining.some((e) => e.uuid === uuid));
    assert.ok(emitted.some((e) => e.event === 'tail_stripped' && e.data.strippedBlocks === 2));
    for (const { uuid } of thinking) {
      await assert.rejects(() => session.sendTurn({ prompt: 'thinking is not a checkpoint', session_id: summary.session_id,
        resume_session_at: uuid }), (e) => e.code === 'UNSAFE_REWIND_ANCHOR');
    }
    assert.equal(calls.length, 1, 'unsafe thinking rewind must not start a query');
    for (const uuid of anchors) {
      await (await session.sendTurn({ prompt: 'rewind retained checkpoint', session_id: summary.session_id,
        resume_session_at: uuid })).completion;
      assert.equal(calls.at(-1).resumeSessionAt, uuid);
    }
  } finally {
    await session.stop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

