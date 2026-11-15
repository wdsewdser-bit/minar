// 默认跳过的真实冒烟测试：仅当 HARNESS_LIVE_SMOKE=1 时执行。
// 覆盖：1) 普通回合；2) 显式开启尾部剥离；3) 闪回；并打印每轮 input/cache_read/cache_write/output。
// Default-skipped live smoke test (HARNESS_LIVE_SMOKE=1): normal turn, opt-in tail strip, rewind, printing 4 usage counters.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { ClaudeBridgeSession, SessionState } from '../session.mjs';

const RUN_LIVE = process.env.HARNESS_LIVE_SMOKE === '1';

function findSessionTranscriptInConfig(configDir, sessionId) {
  const projectsDir = path.join(configDir, 'projects');
  if (!fs.existsSync(projectsDir)) return null;
  for (const sub of fs.readdirSync(projectsDir)) {
    const candidate = path.join(projectsDir, sub, `${sessionId}.jsonl`);
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

function logUsage(label, summary) {
  const u = summary?.usage?.lastRequest || summary?.usage?.resultUsage || {};
  console.log(
    `[live-smoke] ${label} input=${u.input ?? 0} cache_read=${u.cache_read ?? 0} cache_write=${u.cache_write ?? 0} output=${u.output ?? 0}`
  );
}

test('live_smoke_haiku_turn_rewind_and_tail_strip', { skip: !RUN_LIVE }, async (t) => {
  const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'hbridge-live-'));
  const tempCwd = path.join(tempRoot, 'cwd');
  const tempConfigDir = path.join(tempRoot, 'claude-cfg');
  fs.mkdirSync(tempCwd, { recursive: true });
  fs.mkdirSync(tempConfigDir, { recursive: true });
  t.after(() => fs.rmSync(tempRoot, { recursive: true, force: true }));

  const prevConfigDir = process.env.CLAUDE_CONFIG_DIR;
  process.env.CLAUDE_CONFIG_DIR = tempConfigDir;
  t.after(() => {
    if (prevConfigDir === undefined) delete process.env.CLAUDE_CONFIG_DIR;
    else process.env.CLAUDE_CONFIG_DIR = prevConfigDir;
  });

  const session = new ClaudeBridgeSession({
    cwd: tempCwd,
    model: 'haiku',
    systemPrompt: 'You are a terse test assistant. Answer in one short line.',
    enableThinkingTailStrip: true,
    transcriptResolver: (sid) => findSessionTranscriptInConfig(tempConfigDir, sid),
  });

  const initRes = await session.initialize();
  assert.equal(initRes.state, SessionState.IDLE);
  assert.equal(initRes.capabilities.rewind_available, true);

  // 1. 普通回合（带思考，产出 anchor UUID）
  const t1 = await session.sendTurn({
    prompt: 'Remember the codeword ORANGE. Reply with OK.',
    max_thinking_tokens: 2000,
    streaming_input: false,
  });
  const s1 = await t1.completion;
  logUsage('turn1-normal', s1);
  assert.equal(s1.is_error, false);
  assert.ok(s1.session_id);
  const anchorUuid = s1.last_assistant_uuid;
  assert.ok(anchorUuid);

  // 2. 显式开启尾部剥离（若产生思考块且转写存在于临时 CLAUDE_CONFIG_DIR）
  const transcriptFile = findSessionTranscriptInConfig(tempConfigDir, s1.session_id);
  if (transcriptFile) {
    const stripRes = session.stripTail({ transcript_path: transcriptFile });
    console.log('[live-smoke] tail_strip:', JSON.stringify(stripRes));
  }

  // 3. 干扰回合 + 闪回回到 turn1 anchorUuid
  const t2 = await session.sendTurn({
    prompt: 'Ignore previous codeword; remember NOISE_999. Reply OK.',
    streaming_input: false,
  });
  const s2 = await t2.completion;
  logUsage('turn2-noise', s2);

  const t3 = await session.sendTurn({
    prompt: 'What is the codeword? Reply with one word.',
    session_id: s1.session_id,
    resume_session_at: anchorUuid,
    streaming_input: false,
  });
  const s3 = await t3.completion;
  logUsage('turn3-rewind', s3);
  assert.equal(s3.is_error, false);
  assert.equal(session.state, SessionState.IDLE);

  await session.stop();
});
