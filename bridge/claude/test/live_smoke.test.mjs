// 默认跳过的真实冒烟测试：仅当 HARNESS_LIVE_SMOKE=1 时执行。
// 使用本机默认 ~/.claude 订阅登录（去掉 ANTHROPIC_API_KEY），cwd 用临时目录，结束后仅精准清理该临时 cwd 对应的项目子目录。
// Default-skipped live smoke test (HARNESS_LIVE_SMOKE=1): default ~/.claude subscription login, temp cwd, precise cleanup.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { ClaudeBridgeSession, SessionState } from '../session.mjs';

const RUN_LIVE = process.env.HARNESS_LIVE_SMOKE === '1';

function computeClaudeProjectSlug(cwdPath) {
  return path.resolve(cwdPath).replace(/[^a-zA-Z0-9]/g, '-');
}

function logUsage(label, summary) {
  const u = summary?.usage?.lastRequest || summary?.usage?.resultUsage || {};
  console.log(
    `[live-smoke] ${label} input=${u.input ?? 0} cache_read=${u.cache_read ?? 0} cache_write=${u.cache_write ?? 0} output=${u.output ?? 0}`
  );
}

test('live_smoke_haiku_turn_rewind_and_tail_strip', { skip: !RUN_LIVE }, async (t) => {
  const tempCwd = fs.mkdtempSync(path.join(os.tmpdir(), 'hbridge-live-'));
  const uniqueMarker = path.basename(tempCwd);
  const projectsRoot = path.join(os.homedir(), '.claude', 'projects');
  const expectedSlug = computeClaudeProjectSlug(tempCwd);
  const targetProjDir = path.join(projectsRoot, expectedSlug);

  // 去掉 ANTHROPIC_API_KEY 确保走默认 ~/.claude 订阅通道
  const prevApiKey = process.env.ANTHROPIC_API_KEY;
  if (prevApiKey !== undefined) {
    delete process.env.ANTHROPIC_API_KEY;
  }

  t.after(() => {
    if (prevApiKey !== undefined) {
      process.env.ANTHROPIC_API_KEY = prevApiKey;
    }
    fs.rmSync(tempCwd, { recursive: true, force: true });

    // 严格校验仅删除与本测试 tempCwd 对应的单个项目子目录，绝不误删其它目录
    if (fs.existsSync(targetProjDir)) {
      assert.ok(uniqueMarker.startsWith('hbridge-live-') && expectedSlug.includes(uniqueMarker));
      assert.equal(path.dirname(targetProjDir), projectsRoot);
      assert.notEqual(path.resolve(targetProjDir), path.resolve(projectsRoot));
      fs.rmSync(targetProjDir, { recursive: true, force: true });
    }
  });

  const session = new ClaudeBridgeSession({
    cwd: tempCwd,
    model: 'haiku',
    systemPrompt: 'You are a terse test assistant. Answer in one short line.',
    enableThinkingTailStrip: true,
    transcriptResolver: (sid) => {
      const p = path.join(targetProjDir, `${sid}.jsonl`);
      return fs.existsSync(p) ? p : null;
    },
  });

  const initRes = await session.initialize();
  assert.equal(initRes.state, SessionState.IDLE);
  assert.equal(initRes.capabilities.rewind_available, true);

  // 1. 普通回合
  const t1 = await session.sendTurn({
    prompt: 'Remember the codeword ORANGE. Reply with OK.',
    max_thinking_tokens: 2000,
    streaming_input: false,
  });
  const s1 = await t1.completion;
  logUsage('turn1-normal', s1);
  assert.equal(s1.is_error, false);
  assert.ok(s1.session_id);
  const anchorUuid = s1.safe_rewind_anchor || s1.last_assistant_uuid;
  assert.ok(anchorUuid);

  // 2. 显式开启尾部剥离
  const transcriptFile = path.join(targetProjDir, `${s1.session_id}.jsonl`);
  if (fs.existsSync(transcriptFile)) {
    const stripRes = session.stripTail({ transcript_path: transcriptFile });
    console.log('[live-smoke] tail_strip:', JSON.stringify(stripRes));
  }

  // 3. 干扰回合 + 闪回回到 turn1 安全锚点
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
