// 尾部剥离回归与安全测试（仅使用 os.tmpdir() 临时目录，绝不读写 ~/.claude）。
// Tail-strip regression & safety tests (strictly uses os.tmpdir(), never reads/writes ~/.claude).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  StripForbiddenError,
  StripVerificationError,
  parseTranscriptJsonl,
  stripTailFile,
  verifyPostStripCacheHit,
} from '../jsonl_strip.mjs';
import { ClaudeBridgeSession, SessionState } from '../session.mjs';

function makeTempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hbridge-strip-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function writeJsonl(filePath, entries) {
  fs.writeFileSync(filePath, entries.map((e) => JSON.stringify(e)).join('\n') + '\n', 'utf8');
}

function makeTwoTurnTranscript() {
  return [
    { type: 'user', uuid: 'u1', parentUuid: null, message: { role: 'user', content: 'Turn 1 question' } },
    { type: 'assistant', uuid: 'a1-think', parentUuid: 'u1', message: { id: 'm1', role: 'assistant', content: [{ type: 'thinking', thinking: 'secret1', signature: 'sig1' }] } },
    { type: 'assistant', uuid: 'a1-text', parentUuid: 'a1-think', message: { id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'Answer 1' }] } },
    { type: 'user', uuid: 'u2', parentUuid: 'a1-text', message: { role: 'user', content: [{ type: 'text', text: 'Turn 2 question' }] } },
    { type: 'assistant', uuid: 'a2-think', parentUuid: 'u2', message: { id: 'm2', role: 'assistant', content: [{ type: 'thinking', thinking: 'secret2', signature: 'sig2' }] } },
    { type: 'assistant', uuid: 'a2-text', parentUuid: 'a2-think', message: { id: 'm2', role: 'assistant', content: [{ type: 'text', text: 'Answer 2' }] } },
  ];
}

test('jsonl_strip_normal_removes_only_tail_thinking_and_relinks_parentUuid', (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'sess.jsonl');
  const backupDir = path.join(dir, 'backups');
  const entries = makeTwoTurnTranscript();
  writeJsonl(file, entries);

  const res = stripTailFile(file, {
    guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
    backupDir,
  });

  assert.equal(res.changed, true);
  assert.equal(res.strippedBlocks, 1);
  assert.equal(res.droppedEntries, 1);
  assert.ok(res.backupPath && fs.existsSync(res.backupPath));
  assert.equal(res.backupPath.startsWith(backupDir), true);

  const after = parseTranscriptJsonl(fs.readFileSync(file, 'utf8'));
  // 第一轮 thinking 完整保留 / Turn 1 thinking preserved
  assert.equal(after.find((e) => e.uuid === 'a1-think').message.content[0].type, 'thinking');
  // 第二轮 empty thinking 条目被删，a2-text 重挂回 u2 / Turn 2 empty thinking dropped, a2-text relinked to u2
  assert.equal(after.find((e) => e.uuid === 'a2-think'), undefined);
  assert.equal(after.find((e) => e.uuid === 'a2-text').parentUuid, 'u2');
});

test('jsonl_strip_tool_call_turn_removes_both_thinking_blocks', (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'tool-turn.jsonl');
  const entries = [
    { type: 'user', uuid: 'u1', parentUuid: null, message: { role: 'user', content: 'Old turn' } },
    { type: 'assistant', uuid: 'a1-t', parentUuid: 'u1', message: { id: 'm1', role: 'assistant', content: [{ type: 'thinking', thinking: 'old' }] } },
    { type: 'assistant', uuid: 'a1-x', parentUuid: 'a1-t', message: { id: 'm1', role: 'assistant', content: [{ type: 'text', text: 'Old ans' }] } },
    { type: 'user', uuid: 'u2', parentUuid: 'a1-x', message: { role: 'user', content: 'Use tool then reply' } },
    { type: 'assistant', uuid: 'a2-th1', parentUuid: 'u2', message: { id: 'm2', role: 'assistant', content: [{ type: 'thinking', thinking: 'pre-tool' }] } },
    { type: 'assistant', uuid: 'a2-txt1', parentUuid: 'a2-th1', message: { id: 'm2', role: 'assistant', content: [{ type: 'text', text: 'Calling tool' }, { type: 'tool_use', id: 'tu1', name: 'mcp__harness__edit', input: {} }] } },
    { type: 'user', uuid: 'u2-tr', parentUuid: 'a2-txt1', message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tu1', content: [{ type: 'text', text: 'done' }] }] } },
    { type: 'assistant', uuid: 'a2-th2', parentUuid: 'u2-tr', message: { id: 'm3', role: 'assistant', content: [{ type: 'redacted_thinking', data: 'x' }, { type: 'text', text: 'Final ans' }] } },
  ];
  writeJsonl(file, entries);

  const res = stripTailFile(file, {
    guard: { state: SessionState.IDLE, activeProcess: null, activeQuery: null, hasOpenTools: false },
  });

  assert.equal(res.changed, true);
  assert.equal(res.strippedBlocks, 2);
  assert.equal(res.droppedEntries, 1);

  const after = parseTranscriptJsonl(fs.readFileSync(file, 'utf8'));
  // 第一轮保留 / Turn 1 preserved
  assert.equal(after.find((e) => e.uuid === 'a1-t').message.content[0].type, 'thinking');
  // 第二轮两处 thinking 均被剥离 / Both thinking blocks in tool turn stripped
  assert.equal(after.find((e) => e.uuid === 'a2-th1'), undefined);
  assert.equal(after.find((e) => e.uuid === 'a2-txt1').parentUuid, 'u2');
  assert.deepEqual(after.find((e) => e.uuid === 'a2-th2').message.content, [{ type: 'text', text: 'Final ans' }]);
  // 同目录默认 .bak- 备份生成 / Default same-dir .bak- created
  assert.ok(fs.existsSync(res.backupPath));
});

test('jsonl_strip_verification_failure_auto_restores_from_backup_and_warns', async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'corrupt-check.jsonl');
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, 'utf8');

  // 模拟写后破坏内容触发真实校验失败并自动还原 / Simulate corrupted write triggering post-verify failure & restore
  let writeCount = 0;
  const corruptedFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes('.tmp-')) {
        writeCount++;
        // 写入损坏的不匹配 JSONL（删除了非思考文本）
        const bad = makeTwoTurnTranscript().slice(0, 2).map((e) => JSON.stringify(e)).join('\n') + '\n';
        return fs.writeFileSync(p, bad, enc);
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    emitEvent: (ev) => {
      if (ev.event === 'warning') warnings.push(ev);
    },
    selfCheckFn: async () => ({
      checked_at: Date.now(),
      sdk: { available: true, version: '0.3.325', resume_session_at_supported: true, error: null },
      cli: { available: true, version: '2.1.319', resume_session_at_supported: true, error: null },
      rewind_available: true,
      preferred_transport: 'sdk',
      can_tail_strip_thinking: true,
      warnings: [],
    }),
  });
  await session.initialize();

  assert.throws(
    () => session.stripTail({ fsOps: corruptedFs }),
    (err) => err instanceof StripVerificationError && err.details.restored === true
  );
  assert.equal(writeCount, 1);
  // 备份还原后原文件字节级完全一致 / Restored file matches original byte-for-byte
  assert.equal(fs.readFileSync(file, 'utf8'), originalRaw);
  assert.ok(warnings.some((w) => w.data.code === 'TAIL_STRIP_VERIFICATION_FAILED_RESTORED'));
  await session.stop();
});

test('jsonl_strip_mid_write_failure_keeps_original_intact_and_cleans_temp', (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'midwrite.jsonl');
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, 'utf8');

  const failingFs = {
    ...fs,
    writeFileSync(p, data, enc) {
      if (String(p).includes('.tmp-')) {
        fs.writeFileSync(p, '{"partial":', enc);
        throw new Error('Simulated ENOSPC mid-write');
      }
      return fs.writeFileSync(p, data, enc);
    },
  };

  assert.throws(
    () => stripTailFile(file, { fsOps: failingFs }),
    /Simulated ENOSPC mid-write/
  );
  assert.equal(fs.readFileSync(file, 'utf8'), originalRaw);
  const leftoverTmps = fs.readdirSync(dir).filter((f) => f.includes('.tmp-'));
  assert.deepEqual(leftoverTmps, []);
});

test('jsonl_strip_refused_during_gated_and_active_tool_loop', async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'gated.jsonl');
  writeJsonl(file, makeTwoTurnTranscript());
  const originalRaw = fs.readFileSync(file, 'utf8');

  let releaseGate;
  const gateWait = new Promise((r) => {
    releaseGate = r;
  });

  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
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
        yield { type: 'system', subtype: 'init', session_id: 's-gate' };
        yield {
          type: 'assistant',
          uuid: 'a-tool',
          message: { id: 'm-t', role: 'assistant', content: [{ type: 'tool_use', id: 'tu-99', name: 'wait_gate', input: {} }] },
        };
        await gateWait;
        yield {
          type: 'user',
          message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tu-99', content: 'ok' }] },
        };
        yield { type: 'result', subtype: 'success', session_id: 's-gate', result: 'done', is_error: false };
      })(),
  });

  await session.initialize();
  const turn = await session.sendTurn({ prompt: 'run tool' });

  // 等到进入 Gated 状态 / Wait until session transitions to Gated
  await new Promise((resolve) => {
    const check = () => (session.state === SessionState.GATED ? resolve() : setTimeout(check, 5));
    check();
  });

  assert.equal(session.pendingTools.hasOpenTools(), true);
  assert.throws(
    () => session.stripTail(),
    (err) => err instanceof StripForbiddenError && err.code === 'STRIP_FORBIDDEN_IN_STATE'
  );
  // 文件未被触碰，无备份生成 / File untouched, no backup created
  assert.equal(fs.readFileSync(file, 'utf8'), originalRaw);
  assert.equal(fs.readdirSync(dir).filter((f) => f.includes('.bak-')).length, 0);

  releaseGate();
  await turn.completion;
  assert.equal(session.state, SessionState.IDLE);

  // 退回 Idle 且进程已退出后才允许剥离 / Allowed once back in Idle with exited query
  const okRes = session.stripTail();
  assert.equal(okRes.changed, true);
  await session.stop();
});

test('jsonl_strip_post_strip_cache_miss_disables_tail_strip_and_warns', async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, 'cachecheck.jsonl');
  writeJsonl(file, makeTwoTurnTranscript());

  let turnNo = 0;
  const warnings = [];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    emitEvent: (ev) => {
      if (ev.event === 'warning') warnings.push(ev);
    },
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
        turnNo++;
        const cacheRead = turnNo === 1 ? 10000 : 0; // 第二轮剥离后缓存完全未命中
        yield {
          type: 'assistant',
          uuid: `a-${turnNo}`,
          message: {
            id: `msg-${turnNo}`,
            role: 'assistant',
            content: [{ type: 'text', text: 'ok' }],
            usage: { input_tokens: 4, cache_read_input_tokens: cacheRead, cache_creation_input_tokens: 500, output_tokens: 5 },
          },
        };
        yield {
          type: 'result',
          subtype: 'success',
          session_id: 's-cache',
          result: 'ok',
          is_error: false,
          usage: { input_tokens: 4, cache_read_input_tokens: cacheRead, cache_creation_input_tokens: 500, output_tokens: 5 },
        };
      })(),
  });

  await session.initialize();
  const t1 = await session.sendTurn({ prompt: 'turn 1' });
  await t1.completion;

  const st = session.stripTail();
  assert.equal(st.changed, true);

  const t2 = await session.sendTurn({ prompt: 'turn 2' });
  const sum2 = await t2.completion;
  assert.equal(sum2.cache_check.degrade, true);
  assert.equal(session.capabilities.can_tail_strip_thinking, false);
  assert.equal(session.capabilities.thinking_counts_in_later_input, true);
  assert.ok(warnings.some((w) => w.data.code === 'TAIL_STRIP_CACHE_MISS_DEGRADED'));

  const direct = verifyPostStripCacheHit({ prevCacheRead: 10200, nextCacheRead: 10100 });
  assert.equal(direct.hit, true);
  assert.equal(direct.degrade, false);
  await session.stop();
});
