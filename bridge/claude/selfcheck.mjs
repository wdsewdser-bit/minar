// 启动自检：用 require.resolve/import.meta.resolve 定位 SDK、禁止 cmd.exe 拼接、shim 解析失败不阻断 SDK。
// Startup self-check: locate SDK via require.resolve/import.meta.resolve, forbid cmd.exe, non-fatal shim fallback for SDK.

import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { claudeChannel, claudeProcessEnv, INTERACTIVE } from "./channel.mjs";
import { execFileHidden } from "./child-process.mjs";
import { checkPtyPython, INTERACTIVE_LOGIN, interactiveEnv } from "./interactive-env.mjs";
import { stripTailFromEntries } from "./jsonl_strip.mjs";

const require = createRequire(import.meta.url);

export const SELFCHECK_LEAN_ENV = Object.freeze({
  CLAUDE_CODE_DISABLE_CLAUDE_MDS: "1",
  CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
  CLAUDE_CODE_DISABLE_ATTACHMENTS: "1",
  CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: "1",
});

export class UnsafeExecutableError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "UnsafeExecutableError";
    this.code = "UNSAFE_EXECUTABLE";
    this.details = details;
  }
}

function resolveCmdShimToExe(cmdPath) {
  if (!cmdPath || typeof cmdPath !== "string") return null;
  const dir = path.dirname(cmdPath);
  const candidate = path.join(dir, "node_modules", "@anthropic-ai", "claude-code", "bin", "claude.exe");
  if (fs.existsSync(candidate)) return candidate;
  return null;
}

export function resolveClaudeExecutable(explicitPath = null, inheritedOverride = true) {
  const rawCandidate = explicitPath || (inheritedOverride ? process.env.CLAUDE_EXE : null) || null;

  if (process.platform !== "win32") {
    return rawCandidate || "claude";
  }

  if (rawCandidate) {
    if (/\.(cmd|bat)$/i.test(rawCandidate)) {
      const exe = resolveCmdShimToExe(rawCandidate);
      if (exe) return exe;
      throw new UnsafeExecutableError(
        `Refusing .cmd/.bat wrapper on Windows without claude.exe target: ${rawCandidate}`,
        {
          candidate: rawCandidate,
        },
      );
    }
    if (path.isAbsolute(rawCandidate) || rawCandidate.toLowerCase().endsWith(".exe")) {
      return rawCandidate;
    }
  }

  const appData = process.env.APPDATA;
  if (appData && (!rawCandidate || rawCandidate === "claude" || rawCandidate === "claude.exe")) {
    const npmExe = path.join(appData, "npm", "node_modules", "@anthropic-ai", "claude-code", "bin", "claude.exe");
    if (fs.existsSync(npmExe)) return npmExe;
  }

  const pathDirs = (process.env.PATH || "").split(path.delimiter).filter(Boolean);
  for (const dir of pathDirs) {
    const directExe = path.join(dir, "claude.exe");
    if (fs.existsSync(directExe)) return directExe;
    const siblingExe = path.join(dir, "node_modules", "@anthropic-ai", "claude-code", "bin", "claude.exe");
    if (fs.existsSync(siblingExe)) return siblingExe;
  }

  if (rawCandidate) {
    return rawCandidate.toLowerCase().endsWith(".exe") ? rawCandidate : `${rawCandidate}.exe`;
  }
  return "claude.exe";
}

/**
 * 无异常安全解析 claude 可执行文件路径：shim 找不到 .exe 时不抛错，交由自检标记 CLI 不可用。
 * Non-throwing wrapper for resolveClaudeExecutable so constructor never aborts SDK startup on bad shims.
 */
export function safeResolveClaudeExecutable(explicitPath = null, inheritedOverride = true) {
  try {
    return { executable: resolveClaudeExecutable(explicitPath, inheritedOverride), unsafeError: null };
  } catch (err) {
    return { executable: null, unsafeError: err.message, candidate: explicitPath || process.env.CLAUDE_EXE || null };
  }
}

export function assertDirectExecutable(executable) {
  if (!executable || typeof executable !== "string") {
    throw new UnsafeExecutableError("Missing executable path", { executable });
  }
  if (process.platform === "win32" && /\.(cmd|bat)$/i.test(executable)) {
    throw new UnsafeExecutableError(`Refusing to spawn .cmd/.bat wrapper via cmd.exe: ${executable}`, {
      executable,
    });
  }
}

export function defaultCliRunner(executable, args, options = {}) {
  const { timeoutMs = 5000, input = "", env = process.env, cwd = os.tmpdir() } = options;
  return new Promise((resolve) => {
    try {
      assertDirectExecutable(executable);
    } catch (err) {
      resolve({ code: 1, stdout: "", stderr: "", spawnError: err.message });
      return;
    }

    const child = execFileHidden(
      executable,
      args,
      { timeout: timeoutMs, encoding: "utf8", env, cwd, maxBuffer: 1024 * 1024 },
      (err, stdout, stderr) => {
        resolve({
          code: err ? (typeof err.code === "number" ? err.code : 1) : 0,
          stdout: stdout || "",
          stderr: stderr || "",
          spawnError: err && typeof err.code === "string" ? err.message : null,
        });
      },
    );
    if (child.stdin) {
      child.stdin.end(input);
    }
  });
}

function locateInstalledSdkDir() {
  let entryPath = null;
  try {
    entryPath = require.resolve("@anthropic-ai/claude-agent-sdk");
  } catch {
    if (typeof import.meta.resolve === "function") {
      const resolvedUrl = import.meta.resolve("@anthropic-ai/claude-agent-sdk");
      entryPath = resolvedUrl.startsWith("file://") ? fileURLToPath(resolvedUrl) : resolvedUrl;
    }
  }
  return entryPath ? path.dirname(entryPath) : null;
}

export async function checkSdkAvailability(options = {}) {
  const {
    sdkModuleLoader = () => import("@anthropic-ai/claude-agent-sdk"),
    sdkInspector = null,
    sdkDirResolver = locateInstalledSdkDir,
  } = options;

  try {
    const mod = await sdkModuleLoader();
    if (!mod || typeof mod.query !== "function") {
      return {
        available: false,
        version: null,
        resume_session_at_supported: false,
        error: "Agent SDK loaded but query() export is missing or not a function",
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
      const pkgPath = path.join(sdkDir, "package.json");
      if (fs.existsSync(pkgPath)) {
        const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
        version = pkg.version || version;
      }
      const dtsPath = path.join(sdkDir, "sdk.d.ts");
      const mjsPath = path.join(sdkDir, "sdk.mjs");
      if (fs.existsSync(dtsPath)) {
        resumeSupported = fs.readFileSync(dtsPath, "utf8").includes("resumeSessionAt");
      } else if (fs.existsSync(mjsPath)) {
        resumeSupported = fs.readFileSync(mjsPath, "utf8").includes("resumeSessionAt");
      }
    }

    return {
      available: true,
      version,
      resume_session_at_supported: resumeSupported,
      error: resumeSupported ? null : "Agent SDK does not expose resumeSessionAt option",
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

export async function checkCliAvailability(options = {}) {
  const rawExplicit = options.cliExecutable === undefined ? null : options.cliExecutable;
  const resolved = safeResolveClaudeExecutable(rawExplicit);
  if (resolved.unsafeError || !resolved.executable) {
    return {
      available: false,
      executable: null,
      version: null,
      resume_session_at_supported: false,
      error: resolved.unsafeError || "Unable to resolve safe claude executable",
    };
  }
  const cliExecutable = resolved.executable;

  const { cliRunner = defaultCliRunner, timeoutMs = 5000, cwd = os.tmpdir() } = options;

  const isolatedEnv = claudeProcessEnv({ ...process.env, ...SELFCHECK_LEAN_ENV }, options.channel ?? claudeChannel());
  const verRes = await cliRunner(cliExecutable, ["--version"], { timeoutMs, env: isolatedEnv, cwd });
  if (verRes.spawnError || (verRes.code !== 0 && !verRes.stdout.trim())) {
    return {
      available: false,
      executable: cliExecutable,
      version: null,
      resume_session_at_supported: false,
      error: verRes.spawnError || verRes.stderr.trim() || `claude --version exited with ${verRes.code}`,
    };
  }

  const rawVer = (verRes.stdout || verRes.stderr || "").trim();
  const verMatch = rawVer.match(/(\d+\.\d+\.\d+(?:[-+][\w.]+)?)/);
  const version = verMatch ? verMatch[1] : rawVer || null;

  const flagRes = await cliRunner(
    cliExecutable,
    [
      "-p",
      "--setting-sources",
      "project",
      "--strict-mcp-config",
      "--tools",
      "",
      "--disable-slash-commands",
      "--no-chrome",
      "--resume-session-at",
      "00000000-0000-4000-8000-000000000000",
    ],
    { timeoutMs, input: "", env: isolatedEnv, cwd },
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
    error: resumeSupported ? null : combined.trim() || `CLI rejected --resume-session-at (code ${flagRes.code})`,
  };
}

function checkTranscriptStripReadiness() {
  try {
    const sample = [
      { type: "user", uuid: "u1", parentUuid: null, message: { role: "user", content: "hi" } },
      {
        type: "assistant",
        uuid: "a1",
        parentUuid: "u1",
        message: { role: "assistant", content: [{ type: "thinking", thinking: "" }] },
      },
      {
        type: "assistant",
        uuid: "a2",
        parentUuid: "a1",
        message: { role: "assistant", content: [{ type: "text", text: "ok" }] },
      },
    ];
    const res = stripTailFromEntries(sample);
    return res.changed && res.strippedBlocks === 1 && res.droppedEntries === 1 && res.entries[1].parentUuid === "u1";
  } catch {
    return false;
  }
}

export async function checkInteractiveCli({
  cliExecutable,
  cliRunner = defaultCliRunner,
  timeoutMs = 5000,
  inherited = process.env,
  platform = process.platform,
  pythonCheck = checkPtyPython,
} = {}) {
  const failure = (code, error) => ({ available: false, code, error, resume_session_at_supported: false });
  if (platform !== "win32")
    return failure("PTY_PLATFORM_UNSUPPORTED", "Interactive Claude CLI requires Windows ConPTY");
  const resolved = safeResolveClaudeExecutable(cliExecutable, false);
  if (!resolved.executable) return failure("PTY_CLI_MISSING", "Install the official Claude CLI executable");
  let env;
  try {
    env = interactiveEnv(SELFCHECK_LEAN_ENV, inherited);
  } catch (error) {
    return failure(error.code, error.message);
  }
  const opts = { env, cwd: os.tmpdir(), timeoutMs, input: "" };
  const [version, auth, python] = await Promise.all([
    cliRunner(resolved.executable, ["--version"], opts),
    cliRunner(resolved.executable, ["auth", "status", "--json"], opts),
    pythonCheck(opts),
  ]);
  if (version.code !== 0)
    return failure("PTY_CLI_MISSING", "Install the official Claude CLI executable on this machine");
  let loggedIn = false;
  try {
    loggedIn = JSON.parse(auth.stdout)?.loggedIn === true;
  } catch {
    /* never expose authentication output */
  }
  if (!loggedIn || auth.code !== 0)
    return failure("PTY_LOGIN_REQUIRED", "请在 PowerShell 登录独立 Claude 配置：" + INTERACTIVE_LOGIN);
  if (!python) return failure("PTY_PYTHON_MISSING", "Interactive Claude CLI requires a native python.exe on PATH");
  return {
    available: true,
    executable: resolved.executable,
    version: version.stdout.match(/\d+\.\d+\.\d+/)?.[0] ?? null,
    resume_session_at_supported: false,
  };
}

// Cache only successful, static probes. Interactive login and injected probes must run live.
export async function runSelfCheck(options = {}) {
  if (
    options.sdkModuleLoader ||
    options.sdkInspector ||
    options.sdkDirResolver ||
    options.cliRunner ||
    (options.channel ?? claudeChannel()) === INTERACTIVE
  )
    return probe(options);
  let key, file;
  try {
    const { executable } = safeResolveClaudeExecutable(options.cliExecutable);
    const stamp = (file) => {
      const stat = fs.statSync(file);
      return [String(file), stat.size, stat.mtimeMs];
    };
    key = JSON.stringify([
      process.version,
      options.channel ?? claudeChannel(),
      stamp(new URL(import.meta.url)),
      stamp(new URL("./jsonl_strip.mjs", import.meta.url)),
      stamp(path.join(locateInstalledSdkDir(), "package.json")),
      stamp(executable),
    ]);
    file = path.join(process.env.HARNESS_HOME || path.join(os.homedir(), ".harness"), "cache", "claude-selfcheck.json");
    const cached = JSON.parse(fs.readFileSync(file, "utf8"));
    if (cached.key === key && cached.report?.preferred_transport === "sdk") return cached.report;
  } catch {
    /* first start or unavailable installation */
  }
  const report = await probe(options);
  if (file && report.preferred_transport === "sdk" && !report.warnings.length) {
    try {
      fs.mkdirSync(path.dirname(file), { recursive: true });
      const tmp = file + "." + process.pid;
      fs.writeFileSync(tmp, JSON.stringify({ key, report }), { mode: 0o600 });
      fs.renameSync(tmp, file);
    } catch {
      /* optional cache */
    }
  }
  return report;
}

async function probe(options) {
  if ((options.channel ?? claudeChannel()) === INTERACTIVE) {
    const cli = await checkInteractiveCli(options);
    return {
      checked_at: Date.now(),
      sdk: { available: false, error: "disabled in interactive mode" },
      cli,
      rewind_available: false,
      preferred_transport: cli.available ? "cli" : "none",
      can_tail_strip_thinking: false,
      warnings: [
        {
          code: cli.code ?? "INTERACTIVE_CLI_DEGRADED",
          message:
            cli.error ??
            "Interactive CLI: Harness tools only; no images, steer, rewind, fork, keepalive, or in-turn handoff.",
        },
      ],
    };
  }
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
    checkCliAvailability({ cliExecutable, cliRunner, timeoutMs, cwd, channel: options.channel }),
  ]);

  const warnings = [];
  const sdkRewindOk = Boolean(sdk.available && sdk.resume_session_at_supported);
  const cliRewindOk = Boolean(cli.available && cli.resume_session_at_supported);

  if (!sdkRewindOk) {
    warnings.push({
      code: "SDK_UNAVAILABLE_OR_NO_REWIND",
      message: cliRewindOk
        ? `Agent SDK unavailable or lacks resumeSessionAt (${sdk.error || "unknown"}); falling back to CLI --resume-session-at.`
        : `Agent SDK unavailable or lacks resumeSessionAt (${sdk.error || "unknown"}).`,
      details: sdk,
    });
  }

  if (!cliRewindOk) {
    warnings.push({
      code: "CLI_UNAVAILABLE_OR_NO_REWIND",
      message: `Claude CLI unavailable or lacks --resume-session-at (${cli.error || "unknown"}).`,
      details: cli,
    });
  }

  const rewindAvailable = sdkRewindOk || cliRewindOk;
  const preferredTransport = sdkRewindOk
    ? "sdk"
    : cliRewindOk
      ? "cli"
      : sdk.available
        ? "sdk"
        : cli.available
          ? "cli"
          : "none";

  if (!rewindAvailable) {
    warnings.push({
      code: "REWIND_UNAVAILABLE_DEGRADED",
      message:
        "Both Agent SDK resumeSessionAt and CLI --resume-session-at failed self-check; rewind_available=false, degrading to window-handoff compaction only.",
      details: { sdk, cli },
    });
  }

  const canTailStripThinking = checkTranscriptStripReadiness();
  if (!canTailStripThinking) {
    warnings.push({
      code: "TAIL_STRIP_SELFCHECK_FAILED",
      message: "In-memory transcript tail-strip structure check failed; disabling can_tail_strip_thinking.",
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
