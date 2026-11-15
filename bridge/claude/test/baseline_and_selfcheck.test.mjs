// 测试 6.1 纯净初始化基线参数常量与启动自检行为 / Test 6.1 lean baseline constants and startup self-check.
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  CLAUDE_FIXED_OVERHEAD,
  LEAN_CLI_BASELINE,
  LEAN_ENV,
  LEAN_SDK_BASELINE,
  buildCliArgs,
  buildDefaultCapabilities,
  buildSdkOptions,
} from '../session.mjs';
import { runSelfCheck } from '../selfcheck.mjs';

test('baseline_constants_match_spec_6_1_for_sdk_and_cli', () => {
  // 环境变量关闭自动记忆 / CLAUDE.md / 附件 / Git 注入
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_CLAUDE_MDS, '1');
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_AUTO_MEMORY, '1');
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_ATTACHMENTS, '1');
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS, '1');

  // 固定开销常数 (870 / 620 / 3600s)
  assert.equal(CLAUDE_FIXED_OVERHEAD.firstTurnFixedPrefixTokens, 870);
  assert.equal(CLAUDE_FIXED_OVERHEAD.resumeFixedDeltaTokens, 620);
  assert.equal(CLAUDE_FIXED_OVERHEAD.cacheTtlSecs, 3600);

  // SDK 基线选项
  assert.deepEqual(LEAN_SDK_BASELINE.tools, []);
  assert.deepEqual(LEAN_SDK_BASELINE.skills, []);
  assert.deepEqual(LEAN_SDK_BASELINE.settingSources, ['project']);
  assert.equal(LEAN_SDK_BASELINE.strictMcpConfig, true);
  assert.equal(LEAN_SDK_BASELINE.permissionMode, 'dontAsk');
  assert.deepEqual(LEAN_SDK_BASELINE.allowedTools, ['mcp__harness__*']);
  assert.equal(LEAN_SDK_BASELINE.extraArgs['disable-slash-commands'], null);
  assert.equal(LEAN_SDK_BASELINE.extraArgs['no-chrome'], null);

  const sdkOpts = buildSdkOptions({
    cwd: '/tmp/fake-work',
    model: 'haiku',
    resume: 'sid-1',
    resumeSessionAt: 'uuid-1',
  });
  assert.deepEqual(sdkOpts.tools, []);
  assert.deepEqual(sdkOpts.skills, []);
  assert.deepEqual(sdkOpts.settingSources, ['project']);
  assert.equal(sdkOpts.strictMcpConfig, true);
  assert.equal(sdkOpts.permissionMode, 'dontAsk');
  assert.deepEqual(sdkOpts.allowedTools, ['mcp__harness__*']);
  assert.equal(sdkOpts.env.CLAUDE_CODE_DISABLE_AUTO_MEMORY, '1');
  assert.equal(sdkOpts.resume, 'sid-1');
  assert.equal(sdkOpts.resumeSessionAt, 'uuid-1');

  // CLI 基线参数
  const cliArgs = buildCliArgs({
    model: 'haiku',
    mcpConfigPath: '/tmp/empty-mcp.json',
    resume: 'sid-1',
    resumeSessionAt: 'uuid-1',
  });
  assert.ok(LEAN_CLI_BASELINE.includes('--strict-mcp-config'));
  assert.ok(cliArgs.includes('--tools') && cliArgs[cliArgs.indexOf('--tools') + 1] === '');
  assert.ok(cliArgs.includes('--disable-slash-commands'));
  assert.ok(cliArgs.includes('--no-chrome'));
  assert.equal(cliArgs[cliArgs.indexOf('--setting-sources') + 1], 'project');
  assert.ok(cliArgs.includes('--strict-mcp-config'));
  assert.equal(cliArgs[cliArgs.indexOf('--permission-mode') + 1], 'dontAsk');
  assert.equal(cliArgs[cliArgs.indexOf('--allowedTools') + 1], 'mcp__harness__*');
  assert.equal(cliArgs[cliArgs.indexOf('--resume') + 1], 'sid-1');
  assert.equal(cliArgs[cliArgs.indexOf('--resume-session-at') + 1], 'uuid-1');

  // 能力表默认字段 (SPEC 3.2)
  const caps = buildDefaultCapabilities();
  assert.equal(caps.can_strip_thinking_in_window, false);
  assert.equal(caps.can_tail_strip_thinking, true);
  assert.equal(caps.rewind_available, false);
  assert.equal(caps.cache_ttl_secs, 3600);
  assert.equal(caps.lossless_thinking_switch, false);
  assert.equal(caps.squash_strategy, 'ResumeSessionAt');
});

test('selfcheck_both_sdk_and_cli_pass', async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({ available: true, version: '0.3.325', resume_session_at_supported: true }),
    cliExecutable: 'claude.exe',
    cliRunner: async (_exe, args) => {
      if (args.includes('--version')) return { code: 0, stdout: '2.1.319 (Claude Code)\n', stderr: '' };
      if (args.includes('--resume-session-at')) return { code: 1, stdout: '', stderr: 'Error: --resume-session-at requires --resume\n' };
      return { code: 1, stdout: '', stderr: 'unexpected' };
    },
  });

  assert.equal(res.sdk.available, true);
  assert.equal(res.sdk.resume_session_at_supported, true);
  assert.equal(res.cli.available, true);
  assert.equal(res.cli.version, '2.1.319');
  assert.equal(res.cli.resume_session_at_supported, true);
  assert.equal(res.rewind_available, true);
  assert.equal(res.preferred_transport, 'sdk');
  assert.equal(res.can_tail_strip_thinking, true);
  assert.equal(res.warnings.length, 0);
});

test('selfcheck_sdk_missing_falls_back_to_cli_with_warning', async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => {
      throw new Error('Cannot find package @anthropic-ai/claude-agent-sdk');
    },
    cliExecutable: 'claude.exe',
    cliRunner: async (_exe, args) => {
      if (args.includes('--version')) return { code: 0, stdout: '2.1.319 (Claude Code)', stderr: '' };
      if (args.includes('--resume-session-at')) return { code: 1, stdout: '', stderr: 'Error: --resume-session-at requires --resume' };
      return { code: 1, stdout: '', stderr: '' };
    },
  });

  assert.equal(res.sdk.available, false);
  assert.equal(res.cli.resume_session_at_supported, true);
  assert.equal(res.rewind_available, true);
  assert.equal(res.preferred_transport, 'cli');
  assert.ok(res.warnings.some((w) => w.code === 'SDK_UNAVAILABLE_OR_NO_REWIND'));
});

test('selfcheck_both_fail_sets_rewind_unavailable_and_warns', async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({ available: true, version: '0.1.0', resume_session_at_supported: false, error: 'no resumeSessionAt' }),
    cliExecutable: 'claude.exe',
    cliRunner: async (_exe, args) => {
      if (args.includes('--version')) return { code: 0, stdout: '1.0.0', stderr: '' };
      return { code: 1, stdout: '', stderr: "error: unknown option '--resume-session-at'" };
    },
  });

  assert.equal(res.rewind_available, false);
  assert.ok(res.warnings.some((w) => w.code === 'SDK_UNAVAILABLE_OR_NO_REWIND'));
  assert.ok(res.warnings.some((w) => w.code === 'CLI_UNAVAILABLE_OR_NO_REWIND'));
  assert.ok(res.warnings.some((w) => w.code === 'REWIND_UNAVAILABLE_DEGRADED'));
});
