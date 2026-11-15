// 启动自检：检测 CLI 版本、Agent SDK 可用性、resumeSessionAt / --resume-session-at 可用性与基础结构就绪情况。
// Startup self-check: CLI version, Agent SDK availability, resumeSessionAt / --resume-session-at support, never silent on failure.
import { execFile } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import { stripTailFromEntries } from './jsonl_strip.mjs';

const require = createRequire(import.meta.url);

/**
 * 解析本机 claude 可执行文件路径（Windows 优先解析真实 claude.exe 以避开 .cmd EINVAL）。
 * Resolve claude CLI executable path (on Windows, prefer claude.exe to avoid .cmd EINVAL with shell:false).
 */
export function resolveClaudeExecutable(explicitPath = null) {
  if (explicitPath) return explicitPath;
  if (process.env.CLAUDE_EXE) return process.env.CLAUDE_EXE;

  if (process.platform === 'win32') {
    const appData = process.env.APPDATA;
    if (appData) {
      const npmExe = path.join(appData, 'npm', 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
      if (fs.existsSync(npmExe)) return npmExe;
    }
    const pathDirs = (process.env.PATH || '').split(path.delimiter).filter(Boolean);
    for (const dir of pathDirs) {
      const directExe = path.join(dir, 'claude.exe');
      if (fs.existsSync(directExe)) return directExe;
      const npmSiblingExe = path.join(dir, 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
      if (fs.existsSync(npmSiblingExe)) return npmSiblingExe;
    }
    return 'claude.exe';
  }
  return 'claude';
}

/**
 * 默认命令行执行器（不联网、不读取用户会话，带超时保护）。
 * Default CLI runner (offline, no session access, timeout-guarded).
 */
export function defaultCliRunner(executable, args, options = {}) {
  const { timeoutMs = 5000, input = '', env = process.env } = options;
  return new Promise((resolve) => {
    const isCmd = process.platform === 'win32' && /\.(cmd|bat)$/i.test(executable);
    const cmd = isCmd ? (process.env.ComSpec || 'cmd.exe') : executable;
    const cmdArgs = isCmd ? ['/d', '/s', '/c', executable, ...args] : args;

    const child = execFile(
      cmd,
      cmdArgs,
      { timeout: timeoutMs, windowsHide: true, encoding: 'utf8', env, maxBuffer: 1024 * 1024 },
      (err, stdout, stderr) => {
        resolve({
          code: err ? (typeof err.code === 'number' ? err.code : 1) : 0,
          stdout: stdout || '',
          stderr: stderr || '',
          spawnError: err && typeof err.code === 'string' ? err.message : null,
        });
      }
    );
    if (child.stdin) {
      child.stdin.end(input);
    }
  });
}

/**
 * 检测 @anthropic-ai/claude-agent-sdk 可用性与 resumeSessionAt 支持。
 * Check @anthropic-ai/claude-agent-sdk availability and resumeSessionAt support.
 */
export async function checkSdkAvailability(options = {}) {
  const {
    sdkModuleLoader = () => import('@anthropic-ai/claude-agent-sdk'),
    sdkInspector = null,
  } = options;

  try {
    const mod = await sdkModuleLoader();
    if (!mod || typeof mod.query !== 'function') {
      return {
        available: false,
        version: null,
        resume_session_at_supported: false,
        error: 'Agent SDK loaded but query() export is missing or not a function',
      };
    }

    if (sdkInspector) {
      const inspected = await sdkInspector(mod);
      return {
        available: Boolean(inspected?.available ?? true),
        version: inspected?.version ?? null,
        resume_session_at_supported: Boolean(inspected?.resume_session_at_supported),
        error: inspected?.error ?? null,
      };
    }

    // 检查已安装 SDK 的 package.json 与类型/源码中是否包含 resumeSessionAt
    // Inspect installed SDK package.json & d.ts/mjs for resumeSessionAt support
    let version = mod.VERSION || null;
    let resumeSupported = false;
    try {
      const pkgPath = require.resolve('@anthropic-ai/claude-agent-sdk/package.json');
      const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
      version = pkg.version || version;
      const sdkDir = path.dirname(pkgPath);
      const dtsPath = path.join(sdkDir, 'sdk.d.ts');
      const mjsPath = path.join(sdkDir, 'sdk.mjs');
      if (fs.existsSync(dtsPath)) {
        resumeSupported = fs.readFileSync(dtsPath, 'utf8').includes('resumeSessionAt');
      } else if (fs.existsSync(mjsPath)) {
        resumeSupported = fs.readFileSync(mjsPath, 'utf8').includes('resumeSessionAt');
      }
    } catch {
      // 若为虚拟/内存注入模块且带 capabilities 提示，按其声明读取
      resumeSupported = Boolean(mod.supportsResumeSessionAt);
    }

    return {
      available: true,
      version,
      resume_session_at_supported: resumeSupported,
      error: resumeSupported ? null : 'Agent SDK does not expose resumeSessionAt option',
    };
  } catch (err) {
    return {
      available: false,
      version: null,
      resume_session_at_supported: false,
      error: err?.message || String(err),
    };
  }
}

/**
 * 检测本机 claude CLI 版本与隐藏参数 --resume-session-at 支持（零网络请求）。
 * Check local claude CLI version and hidden --resume-session-at flag support (zero network requests).
 */
export async function checkCliAvailability(options = {}) {
  const {
    cliExecutable = resolveClaudeExecutable(),
    cliRunner = defaultCliRunner,
    timeoutMs = 5000,
  } = options;

  const verRes = await cliRunner(cliExecutable, ['--version'], { timeoutMs });
  if (verRes.spawnError || (verRes.code !== 0 && !verRes.stdout.trim())) {
    return {
      available: false,
      executable: cliExecutable,
      version: null,
      resume_session_at_supported: false,
      error: verRes.spawnError || verRes.stderr.trim() || `claude --version exited with ${verRes.code}`,
    };
  }

  const rawVer = (verRes.stdout || verRes.stderr || '').trim();
  const verMatch = rawVer.match(/(\d+\.\d+\.\d+(?:[-+][\w.]+)?)/);
  const version = verMatch ? verMatch[1] : rawVer || null;

  // 不带 --resume 且 stdin 为空地探测 --resume-session-at：CLI 会在发起任何网络请求前校验参数依赖
  // Probe --resume-session-at without --resume and with empty stdin: CLI validates flag before any network call
  const flagRes = await cliRunner(
    cliExecutable,
    ['-p', '--resume-session-at', '00000000-0000-4000-8000-000000000000'],
    { timeoutMs, input: '' }
  );

  if (flagRes.spawnError) {
    return {
      available: true,
      executable: cliExecutable,
      version,
      resume_session_at_supported: false,
      error: flagRes.spawnError,
    };
  }

  const combined = `${flagRes.stdout}\n${flagRes.stderr}`;
  const unknownOption = /unknown option|unrecognized option/i.test(combined);
  const requiresResume = /--resume-session-at requires --resume/i.test(combined);
  const resumeSupported = !unknownOption && (requiresResume || flagRes.code === 0);

  return {
    available: true,
    executable: cliExecutable,
    version,
    resume_session_at_supported: resumeSupported,
    error: resumeSupported ? null : (combined.trim() || `CLI rejected --resume-session-at (code ${flagRes.code})`),
  };
}

/**
 * 内存自检尾部剥离转写逻辑（不碰磁盘/用户目录）。
 * In-memory self-check of transcript tail-strip structure logic (touches zero files).
 */
function checkTranscriptStripReadiness() {
  try {
    const sample = [
      { type: 'user', uuid: 'u1', parentUuid: null, message: { role: 'user', content: 'hi' } },
      { type: 'assistant', uuid: 'a1', parentUuid: 'u1', message: { role: 'assistant', content: [{ type: 'thinking', thinking: '' }] } },
      { type: 'assistant', uuid: 'a2', parentUuid: 'a1', message: { role: 'assistant', content: [{ type: 'text', text: 'ok' }] } },
    ];
    const res = stripTailFromEntries(sample);
    return res.changed && res.strippedBlocks === 1 && res.droppedEntries === 1 && res.entries[1].parentUuid === 'u1';
  } catch {
    return false;
  }
}

/**
 * 执行完整启动自检，汇总能力位与显式告警（任何失败均不静默）。
 * Run full startup self-check, returning capability flags and explicit warnings (never silent).
 */
export async function runSelfCheck(options = {}) {
  const {
    sdkModuleLoader,
    sdkInspector,
    cliExecutable = resolveClaudeExecutable(options.cliExecutable),
    cliRunner = defaultCliRunner,
    timeoutMs = 5000,
  } = options;

  const [sdk, cli] = await Promise.all([
    checkSdkAvailability({ sdkModuleLoader, sdkInspector }),
    checkCliAvailability({ cliExecutable, cliRunner, timeoutMs }),
  ]);

  const warnings = [];
  const sdkRewindOk = Boolean(sdk.available && sdk.resume_session_at_supported);
  const cliRewindOk = Boolean(cli.available && cli.resume_session_at_supported);

  if (!sdkRewindOk) {
    warnings.push({
      code: 'SDK_UNAVAILABLE_OR_NO_REWIND',
      message: cliRewindOk
        ? `Agent SDK unavailable or lacks resumeSessionAt (${sdk.error || 'unknown'}); falling back to CLI --resume-session-at.`
        : `Agent SDK unavailable or lacks resumeSessionAt (${sdk.error || 'unknown'}).`,
      details: sdk,
    });
  }

  if (!cliRewindOk) {
    warnings.push({
      code: 'CLI_UNAVAILABLE_OR_NO_REWIND',
      message: `Claude CLI unavailable or lacks --resume-session-at (${cli.error || 'unknown'}).`,
      details: cli,
    });
  }

  const rewindAvailable = sdkRewindOk || cliRewindOk;
  const preferredTransport = sdkRewindOk ? 'sdk' : cliRewindOk ? 'cli' : (sdk.available ? 'sdk' : cli.available ? 'cli' : 'none');

  if (!rewindAvailable) {
    warnings.push({
      code: 'REWIND_UNAVAILABLE_DEGRADED',
      message: 'Both Agent SDK resumeSessionAt and CLI --resume-session-at failed self-check; rewind_available=false, degrading to window-handoff compaction only.',
      details: { sdk, cli },
    });
  }

  const canTailStripThinking = checkTranscriptStripReadiness();
  if (!canTailStripThinking) {
    warnings.push({
      code: 'TAIL_STRIP_SELFCHECK_FAILED',
      message: 'In-memory transcript tail-strip structure check failed; disabling can_tail_strip_thinking.',
      details: {},
    });
  }

  return {
    checked_at: Date.now(),
    sdk,
    cli,
    rewind_available: rewindAvailable,
    preferred_transport: preferredTransport,
    can_tail_strip_thinking: canTailStripThinking,
    warnings,
  };
}
