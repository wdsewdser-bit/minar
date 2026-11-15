// 默认跳过的真实冒烟测试：仅当 HARNESS_LIVE_SMOKE=1 时执行，只用 haiku 与新建临时目录。
// Default-skipped live smoke test: runs only when HARNESS_LIVE_SMOKE=1, Haiku only, fresh temp cwd.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { ClaudeBridgeSession, SessionState } from '../session.mjs';

const RUN_LIVE = process.env.HARNESS_LIVE_SMOKE === '1';

test('live_smoke_haiku_minimal_turn', { skip: !RUN_LIVE }, async (t) => {
  const tempCwd = fs.mkdtempSync(path.join(os.tmpdir(), 'hbridge-live-'));
  t.after(() => fs.rmSync(tempCwd, { recursive: true, force: true }));

  const session = new ClaudeBridgeSession({
    cwd: tempCwd,
    model: 'haiku',
    systemPrompt: 'Reply with OK only.',
  });

  const initRes = await session.initialize();
  assert.equal(initRes.state, SessionState.IDLE);

  const turn = await session.sendTurn({
    prompt: 'Say OK.',
    streaming_input: false,
  });
  const summary = await turn.completion;
  assert.equal(summary.is_error, false);
  assert.ok(summary.session_id);
  assert.equal(session.state, SessionState.IDLE);

  await session.stop();
});
