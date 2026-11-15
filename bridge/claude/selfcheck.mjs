// 启动自检：用 require.resolve/import.meta.resolve 定位 SDK、禁止 cmd.exe 拼接、隔离标志探测 CLI。
// Startup self-check: locate SDK via require.resolve/import.meta.resolve, forbid cmd.exe wrapper, isolate CLI probe.
import { execFile } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { stripTailFromEntries } from './jsonl_strip.mjs';

const require = createRequire(import.meta.url);

export const SELFCHECK_LEAN_ENV = Object.freeze({
  CLAUDE_CODE_DISABLE_CLAUDE_MDS: '1',
  CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1',
  CLAUDE_CODE_DISABLE_ATTACHMENTS: '1',
  CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: '1',
});

export class UnsafeExecutableError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = 'UnsafeExecutableError';
    this.code = 'UNSAFE_EXECUTABLE';
    this.details = details;
  }
}

function resolveCmdShimToExe(cmdPath) {
  if (!cmdPath || typeof cmdPath !== 'string') return null;
  const dir = path.dirname(cmdPath);
  const candidate = path.join(dir, 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
  if (fs.existsSync(candidate)) return candidate;
  return null;
}

/**
 * 解析并校验 claude 可执行文件路径：
 * Windows 下严格解析为直接可执行 .exe（拒绝回退 cmd.exe /d /s /c 防止参数注入）。
 * Resolve claude executable strictly to a direct binary (.exe on Windows, never cmd.exe wrapper).
 */
export function resolveClaudeExecutable(explicitPath = null) {
  const rawCandidate = explicitPath || process.env.CLAUDE_EXE || null;

  if (process.platform !== 'win32') {
    return rawCandidate || 'claude';
  }

  if (rawCandidate) {
    if (/\.(cmd|bat)$/i.test(rawCandidate)) {
      const exe = resolveCmdShimToExe(rawCandidate);
      if (exe) return exe;
      throw new UnsafeExecutableError(`Refusing .cmd/.bat wrapper on Windows without claude.exe target: ${rawCandidate}`, {
        candidate: rawCandidate,
      });
    }
    if (path.isAbsolute(rawCandidate) || rawCandidate.toLowerCase().endsWith('.exe')) {
      return rawCandidate;
    }
    // 裸命令名（如 "claude"）按 PATH 解析为 .exe
  }

  const appData = process.env.APPDATA;
  if (appData && (!rawCandidate || rawCandidate === 'claude' || rawCandidate === 'claude.exe')) {
    const npmExe = path.join(appData, 'npm', 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
    if (fs.existsSync(npmExe)) return npmExe;
  }

  const pathDirs = (process.env.PATH || '').split(path.delimiter).filter(Boolean);
  for (const dir of pathDirs) {
    const directExe = path.join(dir, 'claude.exe');
    if (fs.existsSync(directExe)) return directExe;
    const siblingExe = path.join(dir, 'node_modules', '@anthropic-ai', 'claude-code', 'bin', 'claude.exe');
    if (fs.existsSync(siblingExe)) return siblingExe;
  }

  if (rawCandidate) {
    return rawCandidate.toLowerCase().endsWith('.exe') ? rawCandidate : `${rawCandidate}.exe`;
  }
  return 'claude.exe';
}

/**
 * 断言可执行文件在 Windows 下绝非 .cmd/.bat（禁止经 cmd.exe 启动）。
 * Assert executable on Windows is never a .cmd/.bat wrapper.
 */
export function assertDirectExecutable(executable) {
  if (process.platform === 'win32' && /\.(cmd|bat)$/i.test(executable)) {
    throw new UnsafeExecutableError(`Refusing to spawn .cmd/.bat wrapper via cmd.exe: ${executable}`, {
      executable,
    });
  }
}

/**
 * 默认离线命令行执行器（直调可执行文件，绝不经 cmd.exe）。
 * Default offline CLI runner (direct execFile, never cmd.exe).
 */
export function defaultCliRunner(executable, args, options = {}) {
  const { timeoutMs = 5000, input = '', env = process.env, cwd = os.tmpdir() } = options;
  return new Promise((resolve) => {
    try {
      assertDirectExecutable(executable);
    } catch (err) {
      resolve({ code: 1, stdout: '', stderr: '', spawnError: err.message });
      return;
    }

    const child = execFile(
      executable,
      args,
      { timeout: timeoutMs, windowsHide: true, encoding: 'utf8', env, cwd, maxBuffer: 1024 * 1024 },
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

function locateInstalledSdkDir() {
  let entryPath = null;
  try {
    entryPath = require.resolve('@anthropic-ai/claude-agent-sdk');
  } catch {
    if (typeof import.meta.resolve === 'function') {
      const resolvedUrl = import.meta.resolve('@anthropic-ai/claude-agent-sdk');
      entryPath = resolvedUrl.startsWith('file://') ? fileURLToPath(resolvedUrl) : resolvedUrl;
    }
  }
  return entryPath ? path.dirname(entryPath) : null;
}

/**
 * 检测 @anthropic-ai/claude-agent-sdk 可用性与 resumeSessionAt 支持（修复 exports 限制）。
 * Check @anthropic-ai/claude-agent-sdk availability & resumeSessionAt support (avoids ERR_PACKAGE_PATH_NOT_EXPORTED).
 */
export async function checkSdkAvailability(options = {}) {
  const {
    sdkModuleLoader = () => import('@anthropic-ai/claude-agent-sdk'),
    sdkInspector = null,
    sdkDirResolver = locateInstalledSdkDir,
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

    let version = mod.VERSION || null;
    let resumeSupported = Boolean(mod.supportsResumeSessionAt);
    const sdkDir = sdkDirResolver();
    if (sdkDir && fs.existsSync(sdkDir)) {
      const pkgPath = path.join(sdkDir, 'package.json');
      if (fs.existsSync(pkgPath)) {
        const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
        version = pkg.version || version;
      }
      const dtsPath = path.join(sdkDir, 'sdk.d.ts');
      const mjsPath = path.join(sdkDir, 'sdk.mjs');
      if (fs.existsSync(dtsPath)) {
        resumeSupported = fs.readFileSync(dtsPath, 'utf8').includes('resumeSessionAt');
      } else if (fs.existsSync(mjsPath)) {
        resumeSupported = fs.readFileSync(mjsPath, 'utf8').includes('resumeSessionAt');
      }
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
 * 检测本机 claude CLI 版本与隐藏参数 --resume-session-at 支持（注入 LEAN_ENV 与隔离标志，零网络请求）。
 * Check local claude CLI version and --resume-session-at support with LEAN_ENV & isolation flags (zero network calls).
 */
export async function checkCliAvailability(options = {}) {
  let cliExecutable;
  try {
    cliExecutable = resolveClaudeExecutable(options.cliExecutable);
  } catch (err) {
    return {
      available: false,
      executable: options.cliExecutable || null,
      version: null,
      resume_session_at_supported: false,
      error: err.message,
    };
  }

  const {
    cliRunner = defaultCliRunner,
    timeoutMs = 5000,
    cwd = os.tmpdir(),
  } = options;

  const isolatedEnv = { ...process.env, ...SELFCHECK_LEAN_ENV };
  const verRes = await cliRunner(cliExecutable, ['--version'], { timeoutMs, env: isolatedEnv, cwd });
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

  // 注入隔离参数 + 空 stdin + 不传 --resume：CLI 会在发起任何请求前校验 --resume-session-at 依赖
  const flagRes = await cliRunner(
    cliExecutable,
    [
      '-p',
      '--setting-sources',
      'project',
      '--strict-mcp-config',
      '--tools',
      '',
      '--disable-slash-commands',
      '--no-chrome',
      '--resume-session-at',
      '00000000-0000-4000-8000-000000000000',
    ],
    { timeoutMs, input: '', env: isolatedEnv, cwd }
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
  const resumeSupported = !unknownOption && requiresResume;

  return {
    available: true,
    executable: cliExecutable,
    version,
    resume_session_at_supported: resumeSupported,
    error: resumeSupported ? null : (combined.trim() || `CLI rejected --resume-session-at (code ${flagRes.code})`),
  };
}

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

export async function runSelfCheck(options = {}) {
  const {
    sdkModuleLoader,
    sdkInspector,
    sdkDirResolver,
    cliExecutable,
    cliRunner = defaultCliRunner,
    timeoutMs = 5000,
    cwd = os.tmpdir(),
  } = options;

  const [sdk, cli] = await Promise.all([
    checkSdkAvailability({ sdkModuleLoader, sdkInspector, sdkDirResolver }),
    checkCliAvailability({ cliExecutable, cliRunner, timeoutMs, cwd }),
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
