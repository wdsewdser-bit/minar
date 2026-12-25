// Claude 订阅桥接会话控制器：严格 8 状态机、单一代际锁、安全异步清理、SDK 优先 + CLI 备用闪回。
// Claude bridge session controller: strict 8-state FSM, single generation lock, awaited child-tree cleanup, SDK-first + CLI-fallback rewind.

import { ChildProcess } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import {
  cacheOptionFingerprint,
  mcpScriptDigest,
  nativeCachePrefix,
  openCacheCatalog,
  recoverCatalog,
  recoverSystem,
  systemDigest,
} from "./cache-baseline.mjs";
import { claudeChannel, claudeProcessEnv, INTERACTIVE } from "./channel.mjs";
import { processesBelow, spawnHidden } from "./child-process.mjs";
import { createInteractiveQuery, preparePtyPrompt } from "./interactive-query.mjs";
import {
  StripConcurrentWriteError,
  StripForbiddenError,
  StripVerificationError,
  stripTailFile,
  verifyPostStripCacheHit,
} from "./jsonl_strip.mjs";
import { AsyncInputQueue, PendingRequestTracker, ToolGateTracker, TurnTracker } from "./pending.mjs";
import { mergeWindows, quotaSampleOrder, rateLimitWindow, usageWindows } from "./quota.mjs";
import { assertDirectExecutable, runSelfCheck, safeResolveClaudeExecutable } from "./selfcheck.mjs";
import { validPrompt } from "./user-content.mjs";

export const SessionState = Object.freeze({
  CLOSED: "Closed",
  STARTING: "Starting",
  IDLE: "Idle",
  REQUESTING: "Requesting",
  GATED: "Gated",
  DRAINING: "Draining",
  STOPPING: "Stopping",
  FAILED: "Failed",
  UNCERTAIN: "Uncertain",
});

export const ALLOWED_TRANSITIONS = Object.freeze({
  [SessionState.CLOSED]: Object.freeze([SessionState.STARTING]),
  [SessionState.STARTING]: Object.freeze([
    SessionState.IDLE,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.IDLE]: Object.freeze([
    SessionState.REQUESTING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.REQUESTING]: Object.freeze([
    SessionState.GATED,
    SessionState.DRAINING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.GATED]: Object.freeze([
    SessionState.REQUESTING,
    SessionState.DRAINING,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.DRAINING]: Object.freeze([
    SessionState.IDLE,
    SessionState.STOPPING,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.STOPPING]: Object.freeze([SessionState.CLOSED, SessionState.FAILED, SessionState.UNCERTAIN]),
  [SessionState.FAILED]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
  [SessionState.UNCERTAIN]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
});

export class InvalidStateTransitionError extends Error {
  constructor(from, to, reason = "") {
    super(`Illegal state transition: ${from} -> ${to}${reason ? ` (${reason})` : ""}`);
    this.name = "InvalidStateTransitionError";
    this.code = "INVALID_STATE_TRANSITION";
    this.from = from;
    this.to = to;
    this.reason = reason;
  }
}

import {
  addUsage,
  declineReason,
  handoffPrompt,
  requestSample,
  transcriptTokens,
  WindowRejected,
  windowClient,
} from "./handoff.mjs";
import { teamUpdates } from "./team-updates.mjs";

export class BridgeError extends Error {
  constructor(code, message, details = {}) {
    super(message);
    this.name = "BridgeError";
    this.code = code;
    this.details = details;
  }
}

// Rust 按错误文字分类，任何 “429” 都会被当成限额；作业 UUID 可能含 429，所以完整原因只放 details。
// The host classifies this text and reads any "429" as a rate limit, so random job ids stay in details only.
function declinedSwitch(code, message, plan) {
  const reason = declineReason(plan);
  const shown = reason?.replace(/-?[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/gi, "") ?? "not reported by the Harness";
  return new BridgeError(code, `${message} Reason: ${shown}.`, { reason });
}

export const LEAN_ENV = Object.freeze({
  CLAUDE_CODE_DISABLE_CLAUDE_MDS: "1",
  CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
  CLAUDE_CODE_DISABLE_ATTACHMENTS: "1",
  CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: "1",
  // SDK 默认把 MCP 工具说明截到 4096 字符，run_code 说明（v1 约 5k、v2 约 6.9k）会被截掉示例和规则。
  // The SDK truncates MCP tool descriptions at 4096 chars by default; run_code's own description is longer.
  CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH: "16384",
  // 子代理等长调用期间没有进度通知，CLI 默认静默 30 分钟就中止；超时由 Harness 自己管理（0 = 关闭）。
  // Long calls such as subagents send no progress, so the CLI would abort after 30 silent minutes; Harness owns timeouts (0 disables).
  CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT: "0",
  // 继承来的 MCP_TOOL_TIMEOUT 是每次调用的硬上限，报进度也不会延长；固定成和 MCP 垫片的兜底时限一样。
  // An inherited MCP_TOOL_TIMEOUT is a hard cap per call that progress never extends; pin it to the MCP adapter's backstop.
  MCP_TOOL_TIMEOUT: "86400000",
});

export const LEAN_SDK_BASELINE = Object.freeze({
  tools: Object.freeze([]),
  skills: Object.freeze([]),
  settingSources: Object.freeze(["project"]),
  strictMcpConfig: true,
  permissionMode: "dontAsk",
  allowedTools: Object.freeze(["mcp__harness__*"]),
  extraArgs: Object.freeze({
    "disable-slash-commands": null,
    "no-chrome": null,
  }),
});

export const LEAN_CLI_BASELINE = Object.freeze([
  "--tools",
  "",
  "--disable-slash-commands",
  "--no-chrome",
  "--setting-sources",
  "project",
  "--strict-mcp-config",
  "--permission-mode",
  "dontAsk",
  "--allowedTools",
  "mcp__harness__*",
]);

export const CLAUDE_FIXED_OVERHEAD = Object.freeze({
  firstTurnFixedPrefixTokens: 870,
  resumeFixedDeltaTokens: 620,
  cacheTtlSecs: 3600,
});

const TAIL_STRIP_COOLDOWN_TURNS = 3;
const SAFE_ID_RE = /^[a-zA-Z0-9._:-]+$/;
const SAFE_MODEL_RE = /^[a-zA-Z0-9._:/-]+$/;
const PROTECTED_CLI_FLAGS = new Set([
  "--permission-mode",
  "--dangerously-skip-permissions",
  "--allow-dangerously-skip-permissions",
  "--allowedtools",
  "--allowed-tools",
  "--setting-sources",
  "--strict-mcp-config",
  "--tools",
]);

function assertSafeCliToken(name, value, pattern = SAFE_ID_RE) {
  if (typeof value !== "string" || value.length === 0 || value.startsWith("-") || !pattern.test(value)) {
    throw new BridgeError("INVALID_ARGUMENT", `Unsafe CLI parameter for ${name}: ${String(value)}`, {
      parameter: name,
    });
  }
}

export function buildDefaultCapabilities(overrides = {}) {
  return {
    supports_vision: true,
    supports_explicit_cache_breakpoints: false,
    lossless_thinking_switch: false,
    squash_strategy: "ResumeSessionAt",
    can_strip_thinking_in_window: false,
    can_tail_strip_thinking: false,
    rewind_available: false,
    cache_ttl_secs: CLAUDE_FIXED_OVERHEAD.cacheTtlSecs,
    thinking_text_available: "Never",
    thinking_counts_in_later_input: true,
    reports_cache_write: true,
    min_cacheable_prefix_tokens: 1024,
    ...overrides,
  };
}

// 真实回合和恢复的保活分叉只能从这里取附加环境：少一个变量，前缀指纹就对不上，保活全部失败。
// Real turns and restored keepalive forks take their extra env only from here; one missing name breaks the prefix fingerprint.
const queryEnv = (base, extra, windowControl) => ({
  ...base,
  ...extra,
  ...(windowControl && { DISABLE_AUTO_COMPACT: "1" }),
});

export function buildSdkOptions(overrides = {}) {
  const {
    cwd,
    model,
    systemPrompt,
    mcpServers = {},
    effort,
    maxThinkingTokens,
    resume,
    resumeSessionAt,
    resumeDropsTurn,
    pathToClaudeCodeExecutable,
    abortController,
    stderr,
    env = {},
    channel = claudeChannel(),
    allowedTools,
    extraArgs,
    ...rest
  } = overrides;

  const mergedAllowedTools = allowedTools ? [...allowedTools] : [...LEAN_SDK_BASELINE.allowedTools];
  const opts = {
    cwd,
    tools: [...LEAN_SDK_BASELINE.tools],
    skills: [...LEAN_SDK_BASELINE.skills],
    settingSources: [...LEAN_SDK_BASELINE.settingSources],
    strictMcpConfig: LEAN_SDK_BASELINE.strictMcpConfig,
    permissionMode: LEAN_SDK_BASELINE.permissionMode,
    allowedTools: mergedAllowedTools,
    mcpServers: { ...mcpServers },
    includePartialMessages: true,
    extraArgs: { ...LEAN_SDK_BASELINE.extraArgs, ...(extraArgs || {}) },
    env: claudeProcessEnv({ ...process.env, ...LEAN_ENV, ...env }, channel),
    ...rest,
  };

  // Harness explicitly pins TTL; a parent Code process may force 5m for its own requests.
  // Keep the real turn and ephemeral fork on the same requested cache tier.
  if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1") {
    if (!opts.env.ANTHROPIC_API_KEY) throw new Error("Claude API key mode requires a key");
    for (const name of [
      "CLAUDE_CODE_OAUTH_TOKEN",
      "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
      "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
      "ANTHROPIC_AUTH_TOKEN",
      "ANTHROPIC_BASE_URL",
      "CLAUDE_CODE_USE_BEDROCK",
      "CLAUDE_CODE_USE_VERTEX",
      "CLAUDE_CODE_USE_FOUNDRY",
      "ENABLE_PROMPT_CACHING_1H",
      "ENABLE_PROMPT_CACHING_1H_BEDROCK",
      "DISABLE_PROMPT_CACHING",
      "DISABLE_PROMPT_CACHING_OPUS",
      "DISABLE_PROMPT_CACHING_SONNET",
      "DISABLE_PROMPT_CACHING_HAIKU",
      "DISABLE_PROMPT_CACHING_FABLE",
      "CLAUDE_CODE_EXTRA_BODY",
    ])
      delete opts.env[name];
    Object.assign(opts.env, {
      CLAUDE_CODE_PROMPT_CACHE_TTL: "5m",
      CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL: "5m",
      CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL: "5m",
      FORCE_PROMPT_CACHING_5M: "1",
    });
    // Let the Agent SDK select its supported entrypoint for API billing.
    delete opts.env.CLAUDE_CODE_ENTRYPOINT;
    // Do not load project credential helpers in this mode.
    opts.settingSources = [];
  } else if (opts.env.CLAUDE_CODE_PROMPT_CACHE_TTL === "1h") opts.env.FORCE_PROMPT_CACHING_5M = "0";
  if (model !== undefined && model !== null) opts.model = model;
  if (systemPrompt !== undefined && systemPrompt !== null) opts.systemPrompt = systemPrompt;
  if (effort !== undefined && effort !== null) opts.effort = effort;
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) opts.maxThinkingTokens = maxThinkingTokens;
  // Non-interactive CC defaults to omitted: request public summaries, not hidden reasoning.
  // extraArgs preserves the existing adaptive/budget semantics of maxThinkingTokens.
  if (maxThinkingTokens !== 0) opts.extraArgs["thinking-display"] = "summarized";
  if (resume) opts.resume = resume;
  if (resumeSessionAt) opts.resumeSessionAt = resumeSessionAt;
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) opts.resumeDropsTurn = resumeDropsTurn;
  if (pathToClaudeCodeExecutable) opts.pathToClaudeCodeExecutable = pathToClaudeCodeExecutable;
  if (abortController) opts.abortController = abortController;
  if (stderr) opts.stderr = stderr;

  return opts;
}

export function buildCliArgs(overrides = {}) {
  const {
    model,
    systemPrompt,
    mcpConfigPath,
    effort,
    maxThinkingTokens,
    resume,
    resumeSessionAt,
    resumeDropsTurn,
    allowedTools,
    streamingInput = true,
    interactive = false,
    prompt = null,
    extraArgs = [],
  } = overrides;

  if (model !== undefined && model !== null) assertSafeCliToken("model", String(model), SAFE_MODEL_RE);
  if (resume !== undefined && resume !== null) assertSafeCliToken("resume", String(resume));
  if (resumeSessionAt !== undefined && resumeSessionAt !== null) {
    assertSafeCliToken("resumeSessionAt", String(resumeSessionAt));
  }
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) {
    assertSafeCliToken("resumeDropsTurn", String(resumeDropsTurn));
  }
  if (mcpConfigPath !== undefined && mcpConfigPath !== null) {
    if (typeof mcpConfigPath !== "string" || mcpConfigPath.length === 0 || mcpConfigPath.startsWith("-")) {
      throw new BridgeError("INVALID_ARGUMENT", "Unsafe CLI parameter for mcpConfigPath");
    }
  }
  if (effort !== undefined && effort !== null) {
    const validEfforts = new Set(["low", "medium", "high", "xhigh", "max"]);
    const s = String(effort);
    if (!validEfforts.has(s) && !/^\d+$/.test(s)) {
      throw new BridgeError("INVALID_ARGUMENT", `Invalid effort level: ${s}`);
    }
  }

  const args = interactive ? [] : ["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages"];
  if (streamingInput && !interactive) {
    args.push("--input-format", "stream-json");
  }

  for (let i = 0; i < LEAN_CLI_BASELINE.length; i++) {
    const token = LEAN_CLI_BASELINE[i];
    if (interactive && token === "--setting-sources") {
      args.push(token, "");
      i++;
      continue;
    }
    if (token === "--allowedTools" && allowedTools) {
      args.push("--allowedTools", allowedTools.join(","));
      i++;
      continue;
    }
    args.push(token);
  }

  if (mcpConfigPath) args.push("--mcp-config", mcpConfigPath);
  if (model) args.push("--model", model);
  if (systemPrompt) args.push("--system-prompt", systemPrompt);
  if (effort !== undefined && effort !== null) args.push("--effort", String(effort));
  if (!interactive && maxThinkingTokens !== 0) args.push("--thinking-display", "summarized");
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) {
    const num = Number(maxThinkingTokens);
    if (!Number.isInteger(num) || num < 0) {
      throw new BridgeError("INVALID_ARGUMENT", `Invalid maxThinkingTokens: ${maxThinkingTokens}`);
    }
    args.push("--max-thinking-tokens", String(num));
  }
  if (resume) args.push("--resume", resume);
  if (resumeSessionAt) args.push("--resume-session-at", resumeSessionAt);
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) {
    args.push("--resume-drops-turn", resumeDropsTurn);
  }
  if (Array.isArray(extraArgs) && extraArgs.length > 0) {
    for (const item of extraArgs) {
      const s = String(item);
      const flagName = s.split("=")[0].toLowerCase();
      if (PROTECTED_CLI_FLAGS.has(flagName)) {
        throw new BridgeError("INVALID_ARGUMENT", `extraArgs cannot override baseline flag: ${flagName}`);
      }
      args.push(s);
    }
  }
  if (!interactive && !streamingInput && typeof prompt === "string") {
    args.push(prompt);
  }
  return args;
}

function defaultCliSpawn(executable, args, options = {}) {
  assertDirectExecutable(executable);
  return spawnHidden(executable, args, {
    ...options,
    shell: false,
  });
}

function defaultTaskkillSpawn(pid) {
  // By its full path: Windows would look in the current directory first, which is the user's workspace.
  const taskkill = path.join(process.env.SystemRoot || "C:\\Windows", "System32", "taskkill.exe");
  return spawnHidden(taskkill, ["/PID", String(pid), "/T", "/F"], {
    shell: false,
    stdio: "ignore",
  });
}

async function defaultSdkQueryLoader() {
  const mod = await import("@anthropic-ai/claude-agent-sdk");
  return mod.query;
}

function transcriptHasRewindAnchor(file, sessionId, anchor) {
  if (!file || typeof anchor !== "string" || !anchor) return false;
  try {
    return fs
      .readFileSync(file, "utf8")
      .split("\n")
      .some((line) => {
        let row;
        try {
          row = JSON.parse(line);
        } catch {
          return false;
        }
        const content = row?.message?.content;
        return (
          row?.uuid === anchor &&
          row.type === "assistant" &&
          row.isSidechain !== true &&
          (row.sessionId == null || row.sessionId === sessionId) &&
          Array.isArray(content) &&
          content.some(
            (block) => typeof block?.type === "string" && !["thinking", "redacted_thinking"].includes(block.type),
          ) &&
          !content.some((block) => block?.type === "tool_use")
        );
      });
  } catch {
    return false;
  }
}

// Called once at candidate SDK submit, before any follow-up or steer enters the queue.
function firstRequestSize(prompt, teamBytes) {
  try {
    if (typeof prompt === "string") return { text_utf8_bytes: Buffer.byteLength(prompt), image_count: 0 };
    if (!Array.isArray(prompt)) return undefined;
    let bytes = 0,
      images = 0,
      referenceBytes = 0;
    for (const [i, block] of prompt.entries()) {
      if (block?.type === "text" && typeof block.text === "string") {
        const size = Buffer.byteLength(block.text);
        bytes += size;
        // Image origins/references sit between the prepared text and the optional team tail.
        if (i > 0 && !(teamBytes && i === prompt.length - 1)) referenceBytes += size;
      } else if (block?.type === "image") images++;
      else return undefined;
    }
    return {
      text_utf8_bytes: bytes,
      image_count: images,
      ...(referenceBytes ? { image_reference_bytes: referenceBytes } : {}),
    };
  } catch {
    return undefined;
  }
}

export class ClaudeBridgeSession {
  constructor(options = {}) {
    this.state = SessionState.CLOSED;
    this.sessionId = options.sessionId || null;
    this.cwd = options.cwd || process.cwd();
    this.model = options.model || null;
    this.systemPrompt = options.systemPrompt || null;
    this.mcpServers = options.mcpServers || {};
    this.mcpConfigPath = options.mcpConfigPath || null;
    this.enableThinkingTailStrip = options.enableThinkingTailStrip ?? false;
    this.transcriptPath = options.transcriptPath || null;
    this.transcriptResolver = options.transcriptResolver || null;
    this.batchTranscriptTimeoutMs = options.batchTranscriptTimeoutMs ?? 10_000;
    this.backupDir = options.backupDir || null;
    this.env = options.env || {};
    this.channel = options.channel ?? claudeChannel();
    this.interactiveQuery = options.interactiveQuery ?? createInteractiveQuery({ buildCliArgs, leanEnv: LEAN_ENV });

    // 构造期绝不因 Windows shim/.cmd 无 .exe 而抛错；交由 initialize() 自检降级
    this.#rawCliExecutable = options.cliExecutable || null;
    this.#explicitCliExecutable = Boolean(options.cliExecutable || process.env.CLAUDE_EXE);
    const resolvedCli = safeResolveClaudeExecutable(this.#rawCliExecutable);
    this.cliExecutable = resolvedCli.executable;
    this.#cliResolutionError = resolvedCli.unsafeError;

    this.interruptTimeoutMs = options.interruptTimeoutMs ?? 5000;
    this.killGraceTimeoutMs = options.killGraceTimeoutMs ?? 1000;

    this.capabilities = buildDefaultCapabilities({
      can_tail_strip_thinking: false,
      thinking_counts_in_later_input: true,
    });
    this.selfcheck = null;
    this.preferredTransport = "none";

    this.pendingRequests = new PendingRequestTracker();
    this.pendingTools = new ToolGateTracker();
    this.activeTurn = null;
    this.lastTurnSummary = null;

    this.#emitEvent = options.emitEvent || (() => {});
    // 额度接口与 Claude 桌面版共用账号限流：最多每分钟查一次，失败从 1 分钟指数退避到 60 分钟。
    // The usage endpoint shares the account rate limit with the Claude app; poll sparingly and back off on failure.
    this.#quotaMinMs = options.quotaMinIntervalMs ?? 60_000;
    this.#quotaResultMinMs = options.quotaResultMinIntervalMs ?? 60_000;
    this.#quotaBackoffMaxMs = options.quotaBackoffMaxMs ?? 60 * 60_000;
    this.#sdkQuery = options.sdkQuery || null;
    this.#sdkQueryLoader = options.sdkQueryLoader || defaultSdkQueryLoader;
    this.#sdkModuleLoader = options.sdkModuleLoader || null;
    this.#sdkInspector = options.sdkInspector || null;
    this.#cliRunner = options.cliRunner || null;
    this.#cliSpawn = options.cliSpawn || defaultCliSpawn;
    this.#taskkillSpawn = options.taskkillSpawn || defaultTaskkillSpawn;
    this.#selfCheckFn = options.selfCheckFn || runSelfCheck;
    this.#stripTailFn = options.stripTailFn || stripTailFile;
    this.#fsOps = options.fsOps || fs;

    this.#activeReader = false;
    this.#activeQuery = null;
    this.#activeChild = null;
    this.#activeInputQueue = null;
    this.#activeAbortController = null;
    this.#pendingStripCacheCheck = null;
    this.#idleWaiters = [];
    // 单一单调代际计数器：stop() 与 #runTurnLoop() 共享同一变量
    this.#turnGeneration = 0;
    this.#initGeneration = 0;
  }

  #quota = { windows: [], observed_at_ms: null, stale: true };
  #quotaDelta = null;
  #quotaOrder = 0n;
  // Local callers can inspect all known windows. The host shares one account
  // across bridges: never stamp another window's cached value with this order.
  #quotaFrame() {
    return this.#quotaDelta ? { ...this.#quota, windows: this.#quotaDelta } : this.#quota;
  }
  async queryUsageFrame() {
    await this.queryUsage();
    return this.#quotaFrame();
  }
  #publishQuota(reading, order, delta = false) {
    if (order <= this.#quotaOrder) return false;
    this.#quotaOrder = order;
    this.#quotaDelta = delta ? reading.windows : null;
    const windows = delta ? mergeWindows(this.#quota.windows, reading.windows) : reading.windows;
    this.#quota = { ...reading, windows, sample_order: order.toString() };
    this.emit("quota", this.#quotaFrame());
    return true;
  }
  #quotaPromise = null;
  #turnQuotaSamples = new Map();
  #quotaDrains = new Map();
  #liveSdkTasks = new Map();

  #observeSdkTasks(msg) {
    if (msg?.type !== "system" || !msg.session_id) return;
    // Native windows can differ within a Harness run. A snapshot only replaces
    // the set belonging to the native conversation that emitted it.
    let tasks = this.#liveSdkTasks.get(msg.session_id) ?? new Set();
    if (msg.subtype === "background_tasks_changed") {
      if (!Array.isArray(msg.tasks)) return;
      tasks = new Set(msg.tasks.map((task) => task?.task_id).filter(Boolean));
    } else if (
      (msg.subtype === "task_started" && msg.is_backgrounded !== false) ||
      (msg.subtype === "task_updated" && msg.patch?.is_backgrounded === true)
    ) {
      tasks.add(msg.task_id);
    } else if (msg.subtype === "task_notification") {
      tasks.delete(msg.task_id);
    } else {
      return;
    }
    if (tasks.size) this.#liveSdkTasks.set(msg.session_id, tasks);
    else this.#liveSdkTasks.delete(msg.session_id);
  }
  #quotaAttempt = 0;
  #quotaFailures = 0;
  #quotaMinMs = 60_000;
  #quotaResultMinMs = 60_000;
  #quotaBackoffMaxMs = 60 * 60_000;
  #quotaGapMs(force) {
    const base = force ? this.#quotaResultMinMs : this.#quotaMinMs;
    if (!this.#quotaFailures) return base;
    return Math.max(base, Math.min(this.#quotaBackoffMaxMs, this.#quotaMinMs * 2 ** (this.#quotaFailures - 1)));
  }
  async queryUsage(force = false) {
    if (this.#quotaPromise) return this.#quotaPromise;
    if (!this.#activeQuery || (this.#quotaAttempt && Date.now() - this.#quotaAttempt < this.#quotaGapMs(force)))
      return this.#quota;
    const method = this.#activeQuery.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET;
    if (typeof method !== "function") return this.#quota;
    this.#quotaAttempt = Date.now();
    const order = quotaSampleOrder();
    this.#quotaPromise = (async () => {
      let timer, windows;
      try {
        const data = await Promise.race([
          method.call(this.#activeQuery, { skipBehaviors: true }),
          new Promise((_, reject) => {
            timer = setTimeout(() => reject(new Error("quota timeout")), 1500);
          }),
        ]);
        windows = usageWindows(data);
      } catch {
        /* a failed poll is not a new reading */
      } finally {
        clearTimeout(timer);
      }
      if (windows?.length) {
        if (this.#publishQuota({ windows, observed_at_ms: Date.now(), stale: false }, order)) this.#quotaFailures = 0;
      } else if (order > this.#quotaOrder) {
        this.#quota = { ...this.#quota, stale: true };
        this.#quotaFailures++;
        this.emit("quota", this.#quotaFrame());
      }
      return this.#quota;
    })();
    try {
      return await this.#quotaPromise;
    } finally {
      this.#quotaPromise = null;
    }
  }
  // A fresh run-boundary sample cannot reuse an in-flight/throttled poll. Use an
  // isolated SDK control channel with NO user input, even while another turn starts.
  async sampleUsage(runId) {
    const unknown = { windows: [], observed_at_ms: null, stale: true };
    if (typeof runId === "string") return this.#turnQuotaSamples.get(runId) ?? unknown;
    if (this.channel === INTERACTIVE)
      throw new BridgeError(
        "PTY_FRESH_QUOTA_UNAVAILABLE",
        "Interactive CLI can report quota only from a completed turn status line",
      );
    if (!this.selfcheck?.sdk?.available) return unknown;
    const abortController = new AbortController();
    const input = new AsyncInputQueue();
    let q, timer;
    try {
      const fetchUsage = async () => {
        const query = this.#sdkQuery || (await this.#sdkQueryLoader());
        if (abortController.signal.aborted) return unknown;
        q = query({
          prompt: input,
          options: buildSdkOptions({
            cwd: this.cwd,
            model: this.model,
            env: this.env,
            channel: this.channel,
            abortController,
            persistSession: false,
            pathToClaudeCodeExecutable: this.#resolvedSdkExecutable(),
          }),
        });
        const order = quotaSampleOrder();
        const data = await q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET({ skipBehaviors: true });
        const observed = Date.now();
        const windows = usageWindows(data, observed);
        return windows.length
          ? { windows, observed_at_ms: observed, stale: false, sample_order: order.toString() }
          : unknown;
      };
      return await Promise.race([
        fetchUsage(),
        new Promise((resolve) => {
          timer = setTimeout(() => resolve(unknown), 1500);
        }),
      ]);
    } catch {
      return unknown;
    } finally {
      clearTimeout(timer);
      input.end();
      abortController.abort();
      try {
        q?.close?.();
      } catch {
        /* isolated probe already closed */
      }
    }
  }
  #sampleResultQuota(runId, boundary, q, frames, input, abortController) {
    // On the final result, retain only the old control channel. Its reader never
    // publishes tail frames or touches the next turn's SDK handles.
    let finish;
    let settleDrain;
    const closed = new Promise((resolve) => {
      finish = resolve;
    });
    const drainDone = new Promise((resolve) => {
      settleDrain = resolve;
    });
    const close = () => {
      if (!this.#quotaDrains.delete(close)) return;
      clearTimeout(timer);
      finish();
      input.end();
      abortController.abort();
      try {
        q.close?.();
      } catch {
        /* SDK already exited */
      }
      settleDrain();
    };
    const timer = setTimeout(close, 1500);
    this.#quotaDrains.set(close, drainDone);
    const order = quotaSampleOrder();
    const sample = (async () => {
      const key = { run_id: runId, boundary_at_ms: boundary };
      try {
        const data = await Promise.race([
          q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET?.({ skipBehaviors: true }),
          closed,
        ]);
        const observed = Date.now();
        const windows = usageWindows(data, observed);
        if (windows.length && this.#quotaDrains.has(close)) {
          const reading = { windows, observed_at_ms: observed, stale: false };
          // Keep the original run reading even if a later sample already won. The
          // host compares sample_order across bridges, independent of this local cache.
          const superseded = !this.#publishQuota(reading, order);
          if (!superseded) this.#quotaFailures = 0;
          return { ...key, ...reading, sample_order: order.toString(), ...(superseded && { superseded }) };
        }
      } catch {
        /* usage is best effort, never a turn error */
      } finally {
        input.end();
      }
      return { ...key, windows: [], observed_at_ms: null, stale: true };
    })();
    this.#turnQuotaSamples.set(runId, sample);
    if (this.#turnQuotaSamples.size > 32) this.#turnQuotaSamples.delete(this.#turnQuotaSamples.keys().next().value);
    void sample.then(async () => {
      try {
        const drain = async () => {
          while (this.#quotaDrains.has(close)) {
            const { value, done } = await frames.next();
            if (done || !this.#quotaDrains.has(close)) break;
            this.#observeSdkTasks(value);
          }
        };
        if (this.#quotaDrains.has(close)) await Promise.race([drain(), closed]);
      } catch {
        /* a detached reader cannot fail another turn */
      } finally {
        close();
      }
    });
  }

  async #awaitQuotaDrains(timeoutMs = 2500) {
    if (!this.#quotaDrains.size) return true;
    const bounded = Math.max(0, Math.min(10_000, Number.isFinite(Number(timeoutMs)) ? Number(timeoutMs) : 2500));
    const deadline = Date.now() + bounded;
    while (this.#quotaDrains.size) {
      const remaining = deadline - Date.now();
      if (remaining <= 0) return false;
      const pending = Array.from(this.#quotaDrains.values());
      let timer;
      const timedOut = await Promise.race([
        Promise.allSettled(pending).then(() => false),
        new Promise((resolve) => {
          timer = setTimeout(() => resolve(true), remaining);
        }),
      ]);
      clearTimeout(timer);
      if (timedOut) return !this.#quotaDrains.size;
    }
    return true;
  }

  #resolvedSdkExecutable() {
    return this.cliExecutable &&
      !/\.(cmd|bat)$/i.test(this.cliExecutable) &&
      (this.#explicitCliExecutable || this.#fsOps.existsSync(this.cliExecutable))
      ? this.cliExecutable
      : undefined;
  }
  #emitEvent;
  #sdkQuery;
  #lastSdkOptions = null;
  #restoredCache = null;
  #lastSdkCost = 0;
  #lastSdkModelUsage = {};
  #probePromise = null;
  #sdkQueryLoader;
  #sdkModuleLoader;
  #sdkInspector;
  #cliRunner;
  #cliSpawn;
  #taskkillSpawn;
  #selfCheckFn;
  #stripTailFn;
  #fsOps;
  #rawCliExecutable;
  #explicitCliExecutable;
  #cliResolutionError;
  #activeReader;
  #activeQuery;
  #activeChild;
  #activeInputQueue;
  #activeAbortController;
  #pendingStripCacheCheck;
  #lastCacheRequest;
  #tailStripGuard = { strikes: 0, cooldown_turns_remaining: 0 };
  #idleWaiters;
  #turnGeneration;
  #initGeneration;
  #stopPromise = null;
  #stripProtectedAnchors = new Map();

  emit(event, data = {}) {
    this.#emitEvent({
      type: "event",
      event,
      session_id: this.sessionId,
      turn_id: this.activeTurn?.turnId || null,
      state: this.state,
      ts: Date.now(),
      data,
    });
  }

  // A deployment hold belongs to exactly one current Minar turn. The keeper
  // owns its deadline; an SDK hook timeout is a crash, not a release signal.
  hotArm({ deploy_id, turn_id }) {
    const turn = this.activeTurn;
    if (!Number.isSafeInteger(deploy_id) || deploy_id <= 0)
      throw new BridgeError("INVALID_ARGUMENT", "Expected deploy_id");
    if (
      turn?.transport !== "sdk" ||
      this.channel === INTERACTIVE ||
      turn.interrupted ||
      (turn_id != null && turn.turnId !== turn_id) ||
      ![SessionState.REQUESTING, SessionState.GATED].includes(this.state)
    ) {
      return { armed: false };
    }
    if (turn.hotGate) throw new BridgeError("HOT_ALREADY_ARMED", "Turn already has a deployment gate");
    const gate = (turn.hotGate = { id: deploy_id });
    // Outlive prepare + pre-drain + rendezvous + abort grace. After the
    // ordered fence only the keeper can decide which writer owns the turn.
    gate.timer = setTimeout(() => {
      if (this.activeTurn === turn && turn.hotGate === gate) this.hotRelease({ deploy_id });
    }, 300_000);
    gate.timer.unref?.();
    return { armed: true, turn_id: turn.turnId };
  }

  hotParkWait({ deploy_id, tool_use_ids }) {
    const turn = this.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id || gate.resume || gate.waitBlocked) return { parked: false };
    // A completed top-level model stream, not merely an early tool_use block.
    // A mixed batch or an in-SDK child still has work outside these host waits.
    const open = this.pendingTools.listOpen().map((t) => t.id);
    const saved = new Set(tool_use_ids);
    if (
      this.state !== SessionState.GATED ||
      !turn.hotMessageEnded ||
      turn.hotNested ||
      !open.length ||
      open.length !== saved.size ||
      !open.every((id) => saved.has(id))
    ) {
      return { parked: false };
    }
    gate.waitBlocked = true;
    this.emit("hot_parked", { deploy_id });
    return { parked: true };
  }

  // Cut a turn that is still inside one model stream (long thinking/text). The brain has
  // already seen every event up to this point, and nothing is open on the host side, so
  // the keeper can hold the rest of stdout for the new brain; later tool calls are
  // deferred by the MCP admission block and replayed after GO.
  hotParkStream({ deploy_id }) {
    const turn = this.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id) return { parked: false, reason: "not armed" };
    if (gate.resume || gate.waitBlocked || gate.streamBlocked) return { parked: false, reason: "already parked" };
    // Named so a rendezvous timeout can say what refused the cut.
    const reason = this.pendingTools.hasOpenTools()
      ? "open tools"
      : this.state !== SessionState.REQUESTING
        ? `state ${this.state}`
        : turn.hotNested
          ? "nested SDK work"
          : turn.interrupted
            ? "interrupted"
            : turn.windowTransition
              ? "window transition"
              : turn.hotVerdict
                ? "undelivered deploy verdict"
                : turn.hostCalls?.size
                  ? "host calls in flight"
                  : null;
    if (reason) return { parked: false, reason };
    gate.streamBlocked = true;
    this.emit("hot_parked", { deploy_id });
    return { parked: true };
  }

  hotCanFence({ deploy_id }) {
    const gate = this.activeTurn?.hotGate;
    if (!gate || gate.id !== deploy_id || !(gate.resume || gate.waitBlocked || gate.streamBlocked))
      throw new BridgeError("HOT_NOT_PARKED", "No matching parked batch");
  }

  async hotFreeze(params) {
    this.hotCanFence(params);
    const turn = this.activeTurn;
    const gate = turn.hotGate;
    // The SDK iterator and PostToolBatch are concurrent. A late buffered
    // message_start can issue window.observe or team.sent after the hook parks.
    // Drain admitted control calls and keep later ones local until GO/rollback.
    gate.hostRelease ??= Promise.withResolvers();
    await Promise.allSettled(turn.hostCalls ?? []);
    this.hotCanFence(params);
    clearTimeout(gate.timer);
  }

  async #hostCall(work) {
    const turn = this.activeTurn;
    const fence = turn?.hotGate?.hostRelease;
    if (fence && !(await fence.promise)) throw new Error("Deployment recovery failed");
    const pending = work();
    if (!turn) return pending;
    (turn.hostCalls ??= new Set()).add(pending);
    try {
      return await pending;
    } finally {
      turn.hostCalls.delete(pending);
    }
  }

  hotRelease({ deploy_id, line }, terminate = false) {
    const turn = this.activeTurn;
    const gate = turn?.hotGate;
    if (!gate || gate.id !== deploy_id) return { released: false };
    clearTimeout(gate.timer);
    delete turn.hotGate;
    gate.hostRelease?.resolve(!terminate);
    const outcome = { line, terminate };
    if (gate.resume) gate.resume.resolve(outcome);
    // A verdict before the first batch is context, not an armed gate.
    else if (line || terminate) turn.hotVerdict = outcome;
    return { released: true };
  }

  async #holdHotBatch(turn, decision) {
    const gate = turn.hotGate;
    let outcome = turn.hotVerdict;
    delete turn.hotVerdict;
    if (gate && !outcome?.terminate) {
      // Overlapping callbacks must not replace an earlier hook's resolver.
      const first = !gate.resume;
      const resume = (gate.resume ??= Promise.withResolvers());
      if (first) this.emit("hot_parked", { deploy_id: gate.id });
      const released = await resume.promise;
      if (released.terminate || (first && released.line)) outcome = released;
    }
    if (!outcome) return decision;
    if (outcome.terminate) return { continue: false, stopReason: outcome.line || "Harness deployment recovery failed" };
    if (!outcome.line) return decision;
    const prior = decision.hookSpecificOutput;
    return {
      ...decision,
      hookSpecificOutput: {
        ...prior,
        hookEventName: "PostToolBatch",
        additionalContext: [prior?.additionalContext, outcome.line].filter(Boolean).join("\n\n"),
      },
    };
  }

  endHotGate(reason) {
    const gate = this.activeTurn?.hotGate;
    if (gate) this.hotRelease({ deploy_id: gate.id, line: reason }, true);
  }

  emitWarning(code, message, details = {}) {
    this.emit("warning", { code, message, details });
  }

  #setTailStripGuard(guard) {
    this.#tailStripGuard = guard;
    const active = Boolean(
      this.enableThinkingTailStrip &&
        this.selfcheck?.can_tail_strip_thinking &&
        guard.strikes < 2 &&
        guard.cooldown_turns_remaining === 0,
    );
    this.capabilities.can_tail_strip_thinking = active;
    this.capabilities.thinking_counts_in_later_input = !active;
  }

  transition(to, reason = "") {
    const from = this.state;
    const allowed = ALLOWED_TRANSITIONS[from];
    if (!allowed?.includes(to)) {
      const err = new InvalidStateTransitionError(from, to, reason);
      this.emit("error", {
        code: err.code,
        message: err.message,
        fatal: false,
        details: { from, to, reason },
      });
      throw err;
    }
    this.state = to;
    this.emit("state_changed", { from, to, reason });
    if (to === SessionState.IDLE) {
      const waiters = this.#idleWaiters.splice(0);
      for (const resolve of waiters) resolve();
    }
    return this.state;
  }

  waitForIdle() {
    if (this.state === SessionState.IDLE) return Promise.resolve();
    if (
      this.state === SessionState.CLOSED ||
      this.state === SessionState.FAILED ||
      this.state === SessionState.UNCERTAIN
    ) {
      return Promise.reject(new BridgeError("SESSION_NOT_ACTIVE", `Session entered terminal state: ${this.state}`));
    }
    return new Promise((resolve, reject) => {
      this.#idleWaiters.push((err) => {
        if (err) reject(err);
        else resolve();
      });
    });
  }

  #rejectIdleWaiters(err) {
    const waiters = this.#idleWaiters.splice(0);
    for (const resolve of waiters) resolve(err);
  }

  /**
   * Ends the CLI and everything it started, and waits until the CLI is really gone. On Linux and macOS it may end by
   * itself first; after the grace period it is killed with a warning.
   */
  async #terminateActiveChildAndWait(child, owns = () => true) {
    if (!child) return { exited: true, forced: false };
    const alreadyExited = () => Boolean(child._bridgeExited || child.exitCode != null || child.signalCode != null);
    const windowsTree = process.platform === "win32" && Number.isInteger(child.pid) && child.pid > 0;
    if (!windowsTree && alreadyExited()) return { exited: true, forced: false };

    let onExit;
    const waitExit = new Promise((resolve) => {
      onExit = () => resolve(true);
      child.once?.("close", onExit);
      child.once?.("exit", onExit);
      if (alreadyExited()) onExit();
    });
    const wait = async (promise, ms) => {
      let timer;
      try {
        return await Promise.race([
          promise,
          new Promise((resolve) => {
            timer = setTimeout(() => resolve(false), ms);
          }),
        ]);
      } finally {
        clearTimeout(timer);
      }
    };
    let endRest;
    try {
      if (windowsTree) {
        // Windows 首次终止即整树清理，绝不先 kill 父进程留下孤儿。
        // First termination is a direct, shell-free taskkill /T /F.
        try {
          const tk = this.#taskkillSpawn(child.pid);
          await wait(
            new Promise((resolve) => {
              tk.once("close", resolve);
              tk.once("error", resolve);
            }),
            1000,
          );
          if (!owns()) return { exited: false, stale: true };
        } catch {
          /* Exit confirmation below remains mandatory. */
        }
      } else {
        if (child instanceof ChildProcess && child.pid) endRest = await processesBelow(child.pid);
        if (!owns()) return { exited: false, stale: true };
        try {
          child.kill?.();
        } catch {
          /* confirm below */
        }
        const exited = await wait(waitExit, Math.max(10, this.killGraceTimeoutMs));
        if (!owns()) return { exited: false, stale: true };
        if (exited || alreadyExited()) return { exited: true, forced: false };
        this.emitWarning(
          "CHILD_KILL_TIMEOUT_FORCE_TREE",
          "Child did not exit in the grace period; forcing termination",
          { pid: child.pid ?? null },
        );
        try {
          child.kill?.("SIGKILL");
        } catch {
          /* confirm below */
        }
      }
      const exited = await wait(waitExit, 300);
      if (!owns()) return { exited: false, stale: true };
      if (!exited && !alreadyExited()) {
        this.emitWarning(
          "CHILD_FORCE_KILL_UNCONFIRMED",
          "Child exit could not be confirmed after force kill; retaining process handle",
          { pid: child.pid ?? null },
        );
      }
      return { exited: Boolean(exited || alreadyExited()), forced: true };
    } finally {
      child.off?.("close", onExit);
      child.off?.("exit", onExit);
      await endRest?.();
    }
  }

  async initialize(params = {}) {
    this.transition(SessionState.STARTING, "initialize");
    const initGen = ++this.#initGeneration;

    try {
      if (params.cwd) this.cwd = params.cwd;
      if (params.model) this.model = params.model;
      if (params.system_prompt !== undefined) this.systemPrompt = params.system_prompt;
      if (params.mcp_servers) this.mcpServers = params.mcp_servers;
      if (params.mcp_config_path !== undefined) this.mcpConfigPath = params.mcp_config_path;
      if (params.session_id) this.sessionId = params.session_id;
      if (params.transcript_path) this.transcriptPath = params.transcript_path;
      if (params.backup_dir !== undefined) this.backupDir = params.backup_dir;
      if (params.env) this.env = { ...this.env, ...params.env };
      if (params.cli_executable) {
        this.#rawCliExecutable = params.cli_executable;
        this.#explicitCliExecutable = true;
        const resolvedCli = safeResolveClaudeExecutable(params.cli_executable);
        this.cliExecutable = resolvedCli.executable;
        this.#cliResolutionError = resolvedCli.unsafeError;
      }
      if (params.enable_thinking_tail_strip !== undefined) {
        this.enableThinkingTailStrip = Boolean(params.enable_thinking_tail_strip);
      }

      const selfCheckOpts = {
        cliExecutable: this.#rawCliExecutable ?? undefined,
        cwd: this.cwd,
        channel: this.channel,
        ...(this.#sdkModuleLoader ? { sdkModuleLoader: this.#sdkModuleLoader } : {}),
        ...(this.#sdkInspector ? { sdkInspector: this.#sdkInspector } : {}),
        ...(this.#cliRunner ? { cliRunner: this.#cliRunner } : {}),
      };
      const sc = await this.#selfCheckFn(selfCheckOpts);

      if (this.state !== SessionState.STARTING || this.#initGeneration !== initGen) {
        throw new BridgeError("SESSION_STOPPED", `Session state changed to ${this.state} during initialization`);
      }

      this.selfcheck = sc;
      if (sc.cli?.executable) {
        this.cliExecutable = sc.cli.executable;
      } else if (this.#cliResolutionError) {
        this.cliExecutable = null;
      }
      this.preferredTransport = sc.preferred_transport;
      this.capabilities = buildDefaultCapabilities({
        rewind_available: this.channel !== INTERACTIVE && Boolean(sc.rewind_available),
        ...(this.channel === INTERACTIVE ? { supports_vision: false, squash_strategy: "WindowHandoff" } : {}),
      });
      this.#setTailStripGuard(this.#tailStripGuard);
      this.#pendingStripCacheCheck = null;
      this.#lastCacheRequest = null;

      for (const w of sc.warnings || []) {
        this.emitWarning(w.code, w.message, w.details || {});
      }

      this.transition(SessionState.IDLE, "selfcheck_complete");
      return {
        state: this.state,
        session_id: this.sessionId,
        preferred_transport: this.preferredTransport,
        capabilities: { ...this.capabilities },
        selfcheck: this.selfcheck,
        baseline: {
          overhead: this.channel === INTERACTIVE ? null : CLAUDE_FIXED_OVERHEAD,
          sdk_keys: Object.keys(LEAN_SDK_BASELINE),
          cli_flags: [...LEAN_CLI_BASELINE],
        },
      };
    } catch (err) {
      if (this.state === SessionState.STARTING && this.#initGeneration === initGen) {
        this.transition(SessionState.FAILED, `initialize_error: ${err.message}`);
        this.emit("error", {
          code: err.code || "INITIALIZE_FAILED",
          message: err.message,
          fatal: true,
          details: {},
        });
      }
      throw err;
    }
  }

  async cacheBaseline({ transcript_path } = {}) {
    const options = this.#lastSdkOptions;
    if (
      this.channel === INTERACTIVE ||
      !options ||
      this.state !== SessionState.IDLE ||
      !this.lastTurnSummary?.cache_baseline_available ||
      !this.sessionId
    )
      return null;
    const { shape, fingerprint } = await nativeCachePrefix(transcript_path, this.sessionId, options.model);
    const system_digest = systemDigest(options.systemPrompt);
    recoverSystem(shape, system_digest);
    const servers = Object.entries(options.mcpServers).map(([name, cfg]) => ({
      name,
      always_load: cfg.alwaysLoad === true,
    }));
    recoverCatalog(shape, servers);
    const scripts = Object.values(options.mcpServers).map((cfg) => cfg.args?.length === 1 && cfg.args[0]);
    if (scripts.some((script) => !script || script !== scripts[0]))
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Unknown MCP shim configuration");
    const mcp_digest = scripts.length ? mcpScriptDigest(scripts[0]) : null;
    const ttl = options.env.CLAUDE_CODE_PROMPT_CACHE_TTL;
    return {
      model: options.model,
      effort: options.effort,
      max_thinking_tokens: options.maxThinkingTokens,
      ttl: ttl === "1h" || ttl === "5m" ? ttl : null,
      servers,
      mcp_digest,
      system_digest,
      transcript_digest: fingerprint,
      options_digest: cacheOptionFingerprint(options, this.channel, this.selfcheck),
    };
  }

  async restoreCacheBaseline({ transcript_path, recipe, mcp_script }) {
    if (this.channel === INTERACTIVE || this.state !== SessionState.IDLE || !this.sessionId || this.lastTurnSummary) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Cannot restore a cache baseline into an active bridge");
    }
    const { shape, fingerprint } = await nativeCachePrefix(transcript_path, this.sessionId, recipe.model);
    const systemPrompt = recoverSystem(shape, recipe.system_digest);
    const tools = recoverCatalog(shape, recipe.servers);
    const allowedTools = [
      ...LEAN_SDK_BASELINE.allowedTools,
      ...recipe.servers.filter((s) => s.name !== "harness").map((s) => "mcp__" + s.name + "__*"),
    ];
    // The stored recipe does not say whether the turn had a window controller, so try both real-turn forms.
    const candidates = [true, false].map((windowControl) =>
      buildSdkOptions({
        cwd: this.cwd,
        model: recipe.model,
        systemPrompt,
        allowedTools,
        effort: recipe.effort,
        maxThinkingTokens: recipe.max_thinking_tokens,
        channel: this.channel,
        pathToClaudeCodeExecutable: this.#resolvedSdkExecutable(),
        env: queryEnv(this.env, recipe.ttl && { CLAUDE_CODE_PROMPT_CACHE_TTL: recipe.ttl }, windowControl),
      }),
    );
    if (fingerprint !== recipe.transcript_digest) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude native transcript changed");
    }
    if (recipe.servers.length && mcpScriptDigest(mcp_script) !== recipe.mcp_digest) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude MCP shim changed");
    }
    const options = candidates.find(
      (o) => cacheOptionFingerprint(o, this.channel, this.selfcheck) === recipe.options_digest,
    );
    if (!options) throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude SDK configuration changed");
    this.#lastSdkOptions = options;
    this.#restoredCache = { tools, servers: recipe.servers, script: mcp_script };
    return { restored: true };
  }

  async cacheKeepalive({ timeout_ms = 60000 } = {}) {
    if (this.channel === INTERACTIVE)
      throw new BridgeError(
        "PTY_KEEPALIVE_UNAVAILABLE",
        "Interactive Claude CLI has no verified ephemeral fork; keepalive is unavailable",
      );
    if (this.#probePromise) throw new BridgeError("KEEPALIVE_BUSY", "A keepalive is already running");
    if (this.#quotaDrains.size) {
      await this.#awaitQuotaDrains(Math.min(2500, Math.max(0, Number(timeout_ms) || 60000)));
    }
    if (this.#probePromise) throw new BridgeError("KEEPALIVE_BUSY", "A keepalive is already running");
    if (
      this.state !== SessionState.IDLE ||
      this.#activeReader ||
      this.#quotaDrains.size ||
      !this.#lastSdkOptions ||
      !this.sessionId ||
      (!this.#restoredCache && !this.lastTurnSummary?.cache_baseline_available)
    ) {
      throw new BridgeError("KEEPALIVE_NO_BASELINE", "An idle completed SDK turn is required");
    }
    const run = async () => {
      const queryFn = this.#sdkQuery || (await this.#sdkQueryLoader());
      const abortController = new AbortController();
      // No new configuration path: same real-turn options; only isolation and lifecycle differ.
      const catalog =
        this.#restoredCache &&
        (await openCacheCatalog(this.#restoredCache.tools, this.#restoredCache.servers, this.#restoredCache.script));
      const options = {
        ...this.#lastSdkOptions,
        resume: this.sessionId,
        resumeSessionAt: undefined,
        resumeDropsTurn: undefined,
        ...(catalog && { mcpServers: catalog.mcpServers }),
        forkSession: true,
        persistSession: false,
        abortController,
        env: {
          ...this.#lastSdkOptions.env,
          CLAUDE_CODE_MAX_OUTPUT_TOKENS: String(Math.max(4, (this.#lastSdkOptions.maxThinkingTokens ?? 0) + 1)),
        },
      };
      const timer = setTimeout(() => abortController.abort(), Math.min(120000, Math.max(1000, timeout_ms)));
      let q;
      try {
        q = queryFn({ prompt: "Reply with OK only.", options });
        let usage = null,
          cost = null,
          result = null;
        let truncated = false;
        try {
          for await (const msg of q) {
            if (msg?.type === "assistant" && msg.message?.usage) usage = msg.message.usage;
            if (msg?.type === "result") {
              result = msg;
              cost =
                !this.#restoredCache && typeof msg.total_cost_usd === "number"
                  ? Math.max(0, msg.total_cost_usd - this.#lastSdkCost)
                  : null;
              usage = msg.usage ?? usage;
            }
          }
        } catch (err) {
          // SDK turns max_tokens termination into an exception at a one-token cap.
          // A reported assistant usage proves the request completed; never retry it.
          if (usage && /response exceeded the \d+ output token maximum/.test(err.message)) truncated = true;
          else throw err;
        }
        if ((!result || result.is_error) && !truncated)
          throw new BridgeError("KEEPALIVE_FAILED", "Ephemeral query failed or ended without result");
        // Never feed these messages through #handleStreamMessage: no session ID, anchors, or UI history changes.
        const modelUsage = {};
        for (const [model, current] of Object.entries(result?.modelUsage ?? {})) {
          const previous = this.#lastSdkModelUsage[model] ?? {};
          modelUsage[model] = Object.fromEntries(
            Object.entries(current).map(([k, v]) => [
              k,
              typeof v === "number" &&
              /^(inputTokens|outputTokens|thinkingTokens|cacheReadInputTokens|cacheCreationInputTokens|cacheCreationEphemeral5mInputTokens|cacheCreationEphemeral1hInputTokens|costUSD|webSearchRequests)$/.test(
                k,
              )
                ? Math.max(0, v - (previous[k] ?? 0))
                : v,
            ]),
          );
        }
        return {
          usage,
          cost_usd: cost,
          model_usage: modelUsage,
          output_truncated: truncated,
          max_output_tokens: Number(options.env.CLAUDE_CODE_MAX_OUTPUT_TOKENS),
        };
      } finally {
        clearTimeout(timer);
        try {
          q?.close?.();
        } finally {
          catalog?.close();
        }
      }
    };
    this.#probePromise = run();
    try {
      return await this.#probePromise;
    } finally {
      this.#probePromise = null;
    }
  }

  async sendTurn(params = {}) {
    // A real turn waits for the ephemeral fork to completely drain.
    if (this.#probePromise) await this.#probePromise.catch(() => {});
    if (this.#activeReader) {
      throw new BridgeError("READER_ALREADY_ACTIVE", "Single stream reader already active");
    }
    if (this.state !== SessionState.IDLE) {
      const err = new InvalidStateTransitionError(
        this.state,
        SessionState.REQUESTING,
        "send_turn is only permitted from Idle",
      );
      this.emit("error", {
        code: err.code,
        message: err.message,
        fatal: false,
        details: { from: this.state, to: SessionState.REQUESTING, reason: "send_turn" },
      });
      throw err;
    }

    let prompt = params.prompt;
    if (this.channel === INTERACTIVE) {
      if (params.transport && params.transport !== "cli")
        throw new BridgeError(
          "PTY_NO_SDK_FALLBACK",
          "The interactive Claude channel does not allow SDK or print-mode fallback",
        );
      if (
        params.use_safe_anchor ||
        params.resume_session_at ||
        params.resumeSessionAt ||
        params.resume_drops_turn ||
        params.resumeDropsTurn
      )
        throw new BridgeError("PTY_REWIND_UNAVAILABLE", "Interactive CLI has no verified rewind support");
      if (params.context_handoff)
        throw new BridgeError("PTY_HANDOFF_UNAVAILABLE", "Interactive CLI does not support in-turn context handoff");
      if (this.preferredTransport !== "cli")
        throw new BridgeError(
          this.selfcheck?.cli?.code ?? "PTY_CLI_MISSING",
          this.selfcheck?.cli?.error ?? "Interactive CLI unavailable",
        );
      prompt = preparePtyPrompt(prompt);
    }
    if (!validPrompt(prompt)) {
      throw new BridgeError("INVALID_ARGUMENT", "sendTurn requires non-empty text or image content blocks");
    }

    const useSafeAnchor = Boolean(params.use_safe_anchor);
    const explicitAnchor = params.resume_session_at ?? params.resumeSessionAt;
    const resumeSessionAt = explicitAnchor ?? (useSafeAnchor ? this.lastTurnSummary?.safe_rewind_anchor : null);
    const resumeDropsTurn = params.resume_drops_turn || params.resumeDropsTurn || undefined;
    const targetSessionId = params.session_id || params.sessionId || this.sessionId;

    if (useSafeAnchor && !resumeSessionAt) {
      throw new BridgeError("UNSAFE_REWIND_ANCHOR", "No tool-closed safe_rewind_anchor is available for rewind", {
        last_assistant_uuid: this.lastTurnSummary?.last_assistant_uuid ?? null,
      });
    }

    if (resumeSessionAt) {
      if (!targetSessionId) {
        throw new BridgeError("INVALID_ARGUMENT", "resume_session_at requires a non-empty session_id");
      }
      if (!this.capabilities.rewind_available) {
        this.emitWarning(
          "REWIND_UNAVAILABLE_DEGRADED",
          "Requested resume_session_at while rewind_available=false; degrading to window-handoff compaction only.",
          { resume_session_at: resumeSessionAt },
        );
        throw new BridgeError(
          "REWIND_UNAVAILABLE",
          "Rewind requested but rewind_available is false; use window handoff instead",
          { resume_session_at: resumeSessionAt, rewind_available: false },
        );
      }
      // The Rust host supplies a sealed anchor and the current native transcript.
      // Recheck membership here so a rebuilt bridge or a removed anchor fails safely.
      const transcript =
        params.transcript_path ??
        params.transcriptPath ??
        this.transcriptResolver?.(targetSessionId, this.cwd) ??
        (targetSessionId === this.sessionId ? this.transcriptPath : null);
      if (
        (this.sessionId && this.sessionId !== targetSessionId) ||
        !transcriptHasRewindAnchor(transcript, targetSessionId, resumeSessionAt)
      ) {
        throw new BridgeError(
          "UNSAFE_REWIND_ANCHOR",
          "Rewind checkpoint UUID is not in the current native transcript",
          { resume_session_at: resumeSessionAt, session_id: targetSessionId },
        );
      }
    }

    if (this.preferredTransport === "none") {
      throw new BridgeError("NO_TRANSPORT_AVAILABLE", "Neither Agent SDK nor Claude CLI is available");
    }

    const transport = params.transport || this.preferredTransport;
    if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1" && (transport !== "sdk" || this.channel === INTERACTIVE)) {
      throw new BridgeError("NO_TRANSPORT_AVAILABLE", "Claude API key mode requires the non-interactive Agent SDK");
    }
    this.#lastSdkOptions = null;
    this.#restoredCache = null;
    if (params.context_handoff?.after_turn && transport !== "sdk") {
      throw new BridgeError(
        "AUTO_HANDOFF_UNAVAILABLE",
        "Automatic context handoff requires Claude SDK; the old window was not resumed.",
      );
    }
    if (params.context_handoff?.safety_switch && transport !== "sdk") {
      throw new BridgeError(
        "SAFETY_HANDOFF_UNAVAILABLE",
        "Safety context handoff requires Claude SDK; the old window was not resumed.",
      );
    }
    if (resumeSessionAt && this.selfcheck) {
      const sdkSupports = Boolean(this.selfcheck.sdk?.available && this.selfcheck.sdk?.resume_session_at_supported);
      const cliSupports = Boolean(this.selfcheck.cli?.available && this.selfcheck.cli?.resume_session_at_supported);
      if ((transport === "sdk" && !sdkSupports) || (transport === "cli" && !cliSupports)) {
        throw new BridgeError(
          "REWIND_UNAVAILABLE",
          `Explicit transport "${transport}" does not support rewind per self-check`,
          { transport, resume_session_at: resumeSessionAt },
        );
      }
    }

    // Rust mirrors the guard so a replaced bridge process can resume the same session.
    const guard = params.tail_strip_guard;
    if (
      this.#tailStripGuard.strikes === 0 &&
      guard &&
      ((guard.strikes === 1 &&
        Number.isInteger(guard.cooldown_turns_remaining) &&
        guard.cooldown_turns_remaining >= 0 &&
        guard.cooldown_turns_remaining <= TAIL_STRIP_COOLDOWN_TURNS) ||
        (guard.strikes === 2 && guard.cooldown_turns_remaining === 0))
    ) {
      this.#setTailStripGuard({ strikes: guard.strikes, cooldown_turns_remaining: guard.cooldown_turns_remaining });
    }

    const turnId = params.turn_id || crypto.randomUUID();
    const quotaRunId =
      params.poll_quota === true && typeof params.quota_run_id === "string" ? params.quota_run_id : null;
    if (quotaRunId) this.#turnQuotaSamples.delete(quotaRunId);
    this.pendingTools.clear();
    this.activeTurn = new TurnTracker({
      turnId,
      transport,
      resumeUsed: Boolean(resumeSessionAt),
      resumeSessionAt,
    });

    this.activeTurn.requestedModel = params.model ?? this.model;
    this.activeTurn.startedAt = Date.now();
    this.activeTurn.systemFingerprint = JSON.stringify(params.system_prompt ?? this.systemPrompt);
    this.transition(SessionState.REQUESTING, `send_turn:${turnId}`);
    this.emit("turn_started", {
      turn_id: turnId,
      transport,
      model: params.model || this.model,
      rewind_used: Boolean(resumeSessionAt),
      resume_session_at: resumeSessionAt,
    });

    const mcpServers = params.mcp_servers ?? this.mcpServers;
    const scoped = Object.entries(mcpServers)
      .filter(([name, config]) => config?.env?.HARNESS_MCP_SERVER === name)
      .map(([name]) => `mcp__${name}__*`);
    const completionPromise = this.#runTurnLoop({
      turnId,
      transport,
      prompt,
      sessionId: targetSessionId,
      resumeSessionAt,
      resumeDropsTurn,
      model: params.model ?? this.model,
      effort: params.effort,
      maxThinkingTokens: params.max_thinking_tokens ?? params.maxThinkingTokens,
      systemPrompt: params.system_prompt ?? this.systemPrompt,
      mcpServers,
      mcpConfigPath: params.mcp_config_path ?? this.mcpConfigPath,
      allowedTools:
        params.allowed_tools ??
        this.allowedTools ??
        (scoped.length ? [...LEAN_SDK_BASELINE.allowedTools, ...scoped] : undefined),
      streamingInput: Array.isArray(prompt) || (params.streaming_input ?? true),
      contextHandoff: params.context_handoff,
      inputBoundaryEndpoint: params.input_boundary_endpoint,
      teamUpdatesEndpoint: params.team_updates_endpoint,
      teamResume: params.team_resume === true,
      teamRoot: params.team_root === true,
      pollQuota: params.poll_quota !== false,
      legacyQuotaResultPoll: params.poll_quota === undefined,
      quotaRunId,
      env: params.env,
    });

    return {
      accepted: true,
      turn_id: turnId,
      transport,
      rewind_used: Boolean(resumeSessionAt),
      completion: completionPromise,
    };
  }

  async #runTurnLoop(turnParams) {
    // 使用与 stop() 共享的单一单调代数 #turnGeneration
    const turnGen = ++this.#turnGeneration;
    this.#activeReader = true;
    let retainChild = false;

    try {
      if (this.channel === INTERACTIVE) {
        await this.#executeSdkSegment(turnParams, turnGen, null);
      } else if (turnParams.transport === "sdk") {
        await this.#executeSdkTurn(turnParams, turnGen);
      } else if (turnParams.transport === "cli") {
        const window = windowClient(turnParams.contextHandoff, turnParams.mcpServers);
        if (window) {
          await window.call("degraded").catch(() => {});
          this.emitWarning("IN_TURN_HANDOFF_UNAVAILABLE", "Claude CLI transport: in-turn handoff is not enabled.");
        }
        if (this.#turnGeneration === turnGen && !this.activeTurn?.interrupted)
          await this.#executeCliTurn(turnParams, turnGen);
      } else {
        throw new BridgeError("NO_TRANSPORT_AVAILABLE", `Unsupported transport: ${turnParams.transport}`);
      }

      if (this.#turnGeneration !== turnGen) {
        return null;
      }

      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, "turn_stream_ended");
      }

      const summary = this.#finalizeTurnSummary();
      if (this.state === SessionState.DRAINING) {
        this.transition(SessionState.IDLE, "turn_completed");
      }
      return summary;
    } catch (cause) {
      let err = cause;
      if (this.#turnGeneration !== turnGen) {
        return null;
      }

      try {
        this.#activeAbortController?.abort();
      } catch {
        /* ignore */
      }
      try {
        this.#activeInputQueue?.end();
      } catch {
        /* ignore */
      }
      try {
        const closing = this.#activeQuery?.close?.();
        if (this.channel === INTERACTIVE) await closing;
      } catch {
        /* preserve original error */
      }
      if (this.#activeChild) {
        const child = this.#activeChild;
        const owns = () => this.#turnGeneration === turnGen && this.#activeChild === child;
        const termination = await this.#terminateActiveChildAndWait(child, owns);
        if (!owns()) return null;
        retainChild = !termination.exited;
        if (retainChild) {
          err = new BridgeError("CHILD_FORCE_KILL_UNCONFIRMED", "Child exit not confirmed; process handle retained");
          if (this.state !== SessionState.FAILED) this.transition(SessionState.FAILED, err.message);
        }
      }

      // 在清理过程中若代际已被 stop()/重启推进，放弃后续状态迁移
      if (this.#turnGeneration !== turnGen) {
        return null;
      }

      this.pendingTools.clear();
      this.pendingRequests.rejectAll(err);

      if (this.state !== SessionState.STOPPING && this.state !== SessionState.CLOSED) {
        const deterministicCodes = new Set(["INVALID_ARGUMENT", "NO_TRANSPORT_AVAILABLE", "UNSAFE_EXECUTABLE"]);
        const hasProgress = Boolean(
          this.activeTurn?.sawAnyOutput ||
            this.activeTurn?.sawToolUse ||
            this.activeTurn?.interrupted ||
            err?.code === "SDK_EOF_WITHOUT_RESULT" ||
            err?.code === "CLI_EOF_WITHOUT_RESULT",
        );
        const nextFault =
          !hasProgress && deterministicCodes.has(err?.code) ? SessionState.FAILED : SessionState.UNCERTAIN;

        if (this.state !== SessionState.FAILED && this.state !== SessionState.UNCERTAIN) {
          this.transition(nextFault, `turn_error: ${err.message}`);
        }
        this.emit("error", {
          code: err.code || "TURN_EXECUTION_FAILED",
          message: err.message,
          fatal: true,
          details: {
            turn_id: turnParams.turnId,
            saw_tool_use: Boolean(this.activeTurn?.sawToolUse),
            ...(err.details?.reason && { reason: err.details.reason }),
          },
        });
        this.#rejectIdleWaiters(err);
      }
      throw err;
    } finally {
      if (this.#turnGeneration === turnGen) {
        this.#activeReader = false;
        this.#activeQuery = null;
        if (!retainChild) this.#activeChild = null;
        this.#activeInputQueue = null;
        this.#activeAbortController = null;
      }
    }
  }

  async #executeSdkTurn(p, turnGen) {
    const window = windowClient(p.contextHandoff, p.mcpServers, (work) => this.#hostCall(work));
    if (!window) {
      if (p.contextHandoff?.after_turn) {
        throw new BridgeError(
          "AUTO_HANDOFF_UNAVAILABLE",
          "Automatic context handoff requires a Harness window controller.",
        );
      }
      if (p.contextHandoff?.safety_switch) {
        throw new BridgeError(
          "SAFETY_HANDOFF_UNAVAILABLE",
          "Safety context handoff requires a Harness window controller.",
        );
      }
      return this.#executeSdkSegment(p, turnGen, null);
    }
    await window.call("enabled").catch(() => {});
    let next = { ...p, mcpServers: window.servers };
    let candidate = null;
    let priorUsage = null;
    let hasWindowUsage = false;
    const active = () => this.#turnGeneration === turnGen && this.activeTurn && !this.activeTurn.interrupted;
    const fresh = (plan) => {
      const prompt = plan.include_images === false ? plan.prompt : handoffPrompt(plan.prompt, p.prompt);
      return {
        ...p,
        mcpServers: window.servers,
        sessionId: null,
        resumeSessionAt: null,
        resumeDropsTurn: null,
        prompt,
        streamingInput: true,
      };
    };
    if (p.contextHandoff.after_turn && active()) {
      const plan = await window.call("prepare_auto");
      if (!active()) return;
      if (!plan.switch)
        throw declinedSwitch(
          "AUTO_HANDOFF_SKIPPED",
          "Automatic context handoff is no longer safe; the old window was not resumed.",
          plan,
        );
      candidate = { ...plan, automatic: true };
      this.activeTurn.windowTransition = true;
      next = fresh(candidate);
    } else if (p.contextHandoff.safety_switch && p.sessionId && active()) {
      // The provider's safety classifier rejected this window's context; retrying in it cannot succeed.
      // Never fall back to the old window: a failed switch must surface as an error.
      const plan = await window.call("prepare_safety", { native: p.sessionId });
      if (!active()) return;
      if (!plan.switch)
        throw declinedSwitch(
          "SAFETY_HANDOFF_UNAVAILABLE",
          "Could not open a new window after a safety block; the old window was not resumed.",
          plan,
        );
      candidate = { ...plan, safety: true };
      this.activeTurn.windowTransition = true;
      next = fresh(candidate);
    } else if (p.contextHandoff.on_resume && p.sessionId && !p.resumeSessionAt && active()) {
      // A resumed child whose old window is already past the force line switches before its first request.
      // Hosts may supply the stored request size for this resume; only legacy/missing usage needs the transcript.
      let tokens = p.contextHandoff.resume_input_tokens;
      if (!Number.isSafeInteger(tokens) || tokens < 0) {
        const file =
          this.transcriptResolver?.(p.sessionId, this.cwd) ??
          (p.sessionId === this.sessionId && this.transcriptPath?.endsWith(p.sessionId + ".jsonl")
            ? this.transcriptPath
            : null);
        tokens = await transcriptTokens(p.sessionId, { ...this.env, ...p.env }, this.cwd, file);
      }
      if (!active()) return;
      const plan = await window.call("prepare_resume", { native: p.sessionId, tokens }).catch(async (error) => {
        await window.call("failed", { message: error.message, continuing_old_window: true }).catch(() => {});
        return null;
      });
      if (!active()) return;
      if (plan?.switch) {
        candidate = { ...plan, resume: true };
        this.activeTurn.windowTransition = true;
        next = fresh(candidate);
      }
    }
    while (active()) {
      let proposal = null;
      let budgetExhausted = false;
      let committed = !candidate;
      let ambiguous = false;
      let observed = Promise.resolve();
      let request = null;
      let failed = null;
      let candidateUsage = null;
      let firstSdkRequest;
      let readyResolve;
      const ready = candidate
        ? new Promise((resolve) => {
            readyResolve = resolve;
          })
        : Promise.resolve(true);
      const seen = new Set();
      const update = (frame) => {
        const sample = requestSample(frame);
        if (!sample || seen.has(sample.request)) return;
        seen.add(sample.request);
        request = sample;
        observed = observed.then(() => window.call("observe", sample)).catch(() => {});
      };
      const hooks = {
        PreToolUse: [
          {
            timeout: 100,
            onFailure: "block",
            hooks: [
              async () => {
                // Candidate tools must not execute unless the actor committed both the epoch and native ref.
                if (!(await ready) || !active())
                  return {
                    hookSpecificOutput: {
                      hookEventName: "PreToolUse",
                      permissionDecision: "deny",
                      permissionDecisionReason: "Candidate context has not been activated",
                    },
                  };
                await observed;
                return {};
              },
            ],
          },
        ],
        PostToolBatch: [
          {
            hooks: [
              async (input) => {
                if (!active() || this.activeTurn.windowSteered || !request || input.session_id !== request.native)
                  return {};
                await observed;
                try {
                  const plan = await window.call("prepare", { native: request.native });
                  if (plan.budget_exhausted && active() && !this.activeTurn.windowSteered) {
                    budgetExhausted = true;
                    return { continue: false, stopReason: "Harness delegation rollover budget exhausted" };
                  }
                  if (plan.switch && active() && !this.activeTurn.windowSteered) {
                    proposal = { ...plan, old: request.native };
                    this.activeTurn.windowTransition = true;
                    return { continue: false, stopReason: "Harness context handoff at a completed tool batch" };
                  }
                  if (plan.switch)
                    await window.call("failed", {
                      message: "A steer or cancellation arrived before the boundary",
                      continuing_old_window: active(),
                    });
                  const rejected = plan.ledger_rejected || plan.switch_rejected;
                  if (rejected)
                    return { hookSpecificOutput: { hookEventName: "PostToolBatch", additionalContext: rejected } };
                  if (plan.need_ledger)
                    return {
                      hookSpecificOutput: {
                        hookEventName: "PostToolBatch",
                        additionalContext:
                          "Ledger is stale. Call ledger_append with the latest progress, next_step and edit anchors, then immediately call context(action:new) yourself. Do not leave the switch for the user to confirm.",
                      },
                    };
                } catch (error) {
                  await window.call("failed", { message: error.message, continuing_old_window: true }).catch(() => {});
                }
                return {};
              },
            ],
          },
        ],
      };
      const control = {
        hooks,
        candidate: Boolean(candidate),
        budgetExhausted: () => budgetExhausted,
        captureFirstRequest: candidate
          ? (prompt, teamBytes) => {
              firstSdkRequest = firstRequestSize(prompt, teamBytes);
              if (firstSdkRequest && teamBytes) firstSdkRequest.team_bytes = teamBytes;
            }
          : undefined,
        frame: async (msg, confirmFirstTeamOffer) => {
          if (!committed) {
            const sample = requestSample(msg);
            if (sample) candidateUsage = msg.message?.usage ?? msg.event?.message?.usage;
            if (!sample || !active()) {
              if (msg.type === "result")
                failed = new Error(msg.result || msg.errors?.join("; ") || "Candidate ended before a model response");
              return false;
            }
            if (sample.tokens >= candidate.limit_tokens) {
              throw new BridgeError(
                "HANDOFF_PREFIX_TOO_LARGE",
                "The first request in the candidate context already uses " +
                  sample.tokens +
                  " / " +
                  candidate.limit_tokens +
                  " input tokens. Shorten the continuation context before retrying.",
              );
            }
            // A real model request in the fresh conversation answered; release no tools before commit.
            for (let attempt = 0; attempt < 3; ++attempt) {
              try {
                const reply = await window.call("commit", {
                  native: sample.native,
                  token: candidate.token,
                  system_prompt: next.systemPrompt ?? null,
                  first_sdk_request: firstSdkRequest,
                });
                if (!reply.committed) throw new Error("Missing commit acknowledgment");
                committed = true;
                ambiguous = false;
                break;
              } catch (error) {
                failed = error;
                ambiguous = !(error instanceof WindowRejected);
                if (!ambiguous) break;
              }
            }
            if (!committed) {
              readyResolve(false);
              throw failed;
            }
            // The new native model answered, and its window was activated. Confirm the
            // offered prefix before releasing candidate tools (including the next batch).
            await confirmFirstTeamOffer?.();
            this.activeTurn?.beginNativeWindow();
            if (this.activeTurn) this.activeTurn.windowTransition = false;
            this.emit("window_handoff", { session_id: sample.native, previous_session_id: candidate.old });
          }
          update(msg);
          readyResolve?.(true);
          if (msg.type === "result") {
            if (proposal && !msg.is_error && msg.stop_reason === "tool_use") {
              hasWindowUsage = true;
              priorUsage = addUsage(priorUsage, msg.usage);
              this.emit("window_usage", { usage: msg.usage ?? null });
              return false; // This result ends only the native window, never the Harness run.
            }
            if (proposal) {
              await window
                .call("failed", {
                  message: "Claude did not stop successfully at the tool boundary",
                  continuing_old_window: false,
                })
                .catch(() => {});
              proposal = null;
            }
            await observed;
            const normal =
              msg.is_error === false &&
              (["end_turn", "stop", "stop_sequence"].includes(msg.stop_reason) ||
                (msg.stop_reason == null && msg.subtype === "success"));
            await window.call("complete", { normal }).catch(() => {});
            if (hasWindowUsage) {
              // Keep the legacy aggregate on the result and expose its final segment separately
              // so the host can distinguish a reported result from a lower bound.
              msg.harness_window_result_usage = msg.usage ?? null;
              if (priorUsage && msg.usage) msg.usage = addUsage(priorUsage, msg.usage);
            }
          }
          return true;
        },
      };
      try {
        await this.#executeSdkSegment(next, turnGen, control);
        await observed;
      } catch (error) {
        failed = error;
        if (committed || !active()) throw error;
      } finally {
        readyResolve?.(false);
      }
      if (candidate && !committed && candidateUsage && this.#turnGeneration === turnGen) {
        // Activation gates tools and text, not billing. A rejected candidate may already have called the model.
        hasWindowUsage = true;
        priorUsage = addUsage(priorUsage, candidateUsage);
        this.emit("window_usage", { usage: candidateUsage, rejected_candidate: true });
      }
      if (!active()) return;
      if (candidate && !committed) {
        const reason = failed?.message || "Candidate did not report a native model request";
        const tooLarge = failed?.code === "HANDOFF_PREFIX_TOO_LARGE";
        const noFallback = Boolean(candidate.automatic || candidate.safety);
        await window
          .call("failed", {
            message: reason,
            code: failed?.code,
            continuing_old_window: !noFallback && !ambiguous && !tooLarge,
          })
          .catch(() => {});
        if (tooLarge) throw failed;
        if (ambiguous) throw new BridgeError("HANDOFF_COMMIT_UNCERTAIN", reason);
        if (candidate.safety) throw new BridgeError("SAFETY_HANDOFF_FAILED", reason);
        if (candidate.automatic) throw new BridgeError("AUTO_HANDOFF_FAILED", reason);
        // A failed resume switch has not delivered the new request yet, so send the original turn.
        next = candidate.resume
          ? { ...p, mcpServers: window.servers }
          : {
              ...p,
              mcpServers: window.servers,
              sessionId: candidate.old,
              resumeSessionAt: null,
              resumeDropsTurn: null,
              prompt:
                "Harness could not open a new context window. Continue the previous task in this window from the completed tool results. Do not repeat those calls.",
            };
        candidate = null;
        this.activeTurn.windowTransition = false;
        continue;
      }
      if (!proposal) return;
      candidate = proposal;
      next = fresh(candidate);
    }
  }

  async #executeSdkSegment(p, turnGen, control) {
    const interactive = this.channel === INTERACTIVE;
    const queryFn = interactive ? this.interactiveQuery : this.#sdkQuery || (await this.#sdkQueryLoader());
    // await loader 返回后立刻检查代际：若已过期绝不启动或发布新句柄
    if (this.#turnGeneration !== turnGen) {
      return;
    }

    const abortController = new AbortController();
    const team =
      !interactive &&
      teamUpdates(
        p.teamUpdatesEndpoint,
        p.mcpServers?.harness?.env?.HARNESS_MCP_TOKEN,
        (code, text) => this.emitWarning(code, text),
        (work) => this.#hostCall(work),
      );
    let initialPrompt = p.prompt;
    let teamTail = "",
      confirmFirstTeamOffer;
    if ((control?.candidate || p.teamResume || p.teamRoot) && team) {
      const update = await team.offer("offer_window");
      if (this.#turnGeneration !== turnGen || this.activeTurn?.interrupted) return;
      if (update) {
        teamTail = "\n\n" + update.text;
        initialPrompt = Array.isArray(p.prompt) ? [...p.prompt, { type: "text", text: teamTail }] : p.prompt + teamTail;
        confirmFirstTeamOffer = () => team.sent(update.through);
      }
    }
    const inputQueue = new AsyncInputQueue(initialPrompt, p.sessionId || "");
    const startupTimer = control?.candidate ? setTimeout(() => abortController.abort(), 90_000) : null;
    let detached = false;

    const resolvedCli = interactive ? this.cliExecutable : this.#resolvedSdkExecutable();

    const hooks = control?.hooks ?? {};
    const windowBatch = hooks.PostToolBatch?.[0];
    let requestedStop = false;
    let stoppedBatch = null;
    const tryBatchStop = async () => {
      const turn = this.activeTurn;
      const active = () =>
        this.#turnGeneration === turnGen &&
        turn &&
        turn === this.activeTurn &&
        !turn.interrupted &&
        !turn.windowTransition;
      if (!active()) return false;
      let waiting = false;
      const token = p.mcpServers?.harness?.env?.HARNESS_MCP_TOKEN;
      if (p.inputBoundaryEndpoint && token) {
        try {
          const res = await fetch(p.inputBoundaryEndpoint, {
            headers: { "x-harness-mcp-token": token },
            signal: AbortSignal.timeout(1000),
          });
          waiting = res.ok && (await res.json()).waiting === true;
        } catch {
          /* If the host cannot confirm, keep normal next-turn delivery. */
        }
      }
      if (!waiting || !active()) return false;
      requestedStop = true;
      return true;
    };
    const stop = { continue: false, stopReason: "Harness user input waiting at a completed tool batch" };
    const batchHook = async (...args) => {
      // A subagent's completed batch is not the parent SDK turn's boundary.
      if (args[0]?.agent_id) return {};
      // A double-failed deployment has no brain to answer window/team/input callbacks.
      if (this.activeTurn?.hotVerdict?.terminate) return this.#holdHotBatch(this.activeTurn, {});
      if (await tryBatchStop()) {
        stoppedBatch = args[0] ?? {};
        return stop;
      }
      let decision = (await windowBatch?.hooks[0](...args)) ?? {};
      if (decision.continue === false && control?.budgetExhausted?.()) {
        requestedStop = true;
        stoppedBatch = args[0] ?? {};
      }
      if (windowBatch && decision.continue !== false && (await tryBatchStop())) {
        stoppedBatch = args[0] ?? {};
        return stop;
      }
      if (team && decision.continue !== false && this.#turnGeneration === turnGen && !this.activeTurn?.interrupted) {
        decision = await team.append(decision, args[0]);
      }
      const turn = this.activeTurn;
      if (
        (turn?.hotGate || turn?.hotVerdict) &&
        this.#turnGeneration === turnGen &&
        !turn.interrupted &&
        !turn.windowTransition &&
        decision.continue !== false
      ) {
        return this.#holdHotBatch(turn, decision);
      }
      return decision;
    };
    const sdkOptions = buildSdkOptions({
      cwd: this.cwd,
      model: p.model,
      systemPrompt: p.systemPrompt,
      mcpServers: p.mcpServers,
      effort: p.effort,
      maxThinkingTokens: p.maxThinkingTokens,
      resume: p.sessionId || undefined,
      resumeSessionAt: p.resumeSessionAt || undefined,
      resumeDropsTurn: p.resumeDropsTurn,
      pathToClaudeCodeExecutable: resolvedCli,
      allowedTools: p.allowedTools,
      env: queryEnv(this.env, p.env, control),
      channel: this.channel,
      abortController,
      ...(!interactive ? { hooks: { ...hooks, PostToolBatch: [{ ...windowBatch, hooks: [batchHook] }] } } : {}),
      stderr: (chunk) => {
        if (!detached && chunk && chunk.trim()) {
          this.emit("stderr", { text: chunk });
        }
      },
    });

    // Keep the exact options produced by the real-turn builder, including MCP and thinking.
    const { hooks: _turnHooks, ...cacheOptions } = sdkOptions;
    if (!interactive) this.#lastSdkOptions = cacheOptions;
    const promptArg = !interactive && (p.streamingInput || p.quotaRunId) ? inputQueue : initialPrompt;
    if (!interactive) control?.captureFirstRequest?.(initialPrompt, Buffer.byteLength(teamTail));
    const q = queryFn({ prompt: promptArg, options: sdkOptions });

    // 若调用同步期内状态已被 stop() 推进，立刻关闭并丢弃，禁止写入成员句柄
    if (this.#turnGeneration !== turnGen) {
      inputQueue.end();
      try {
        abortController.abort();
        q?.close?.();
      } catch {
        /* ignore */
      }
      return;
    }

    this.#activeAbortController = abortController;
    this.#activeInputQueue = inputQueue;
    this.#activeQuery = q;

    let receivedResult = false;
    let cutAtStop = false;
    try {
      // Returning from for-await would close the SDK transport before the
      // detached result sample had settled.
      const frames = q[Symbol.asyncIterator]();
      while (true) {
        const { value, done } = await frames.next().catch((error) => {
          if (cutAtStop) return { done: true }; // The SDK throws the error result settled below once more.
          throw error;
        });
        if (done || this.#turnGeneration !== turnGen) break;
        // Our hook stopped the CLI after a finished tool batch, but the connection had dropped behind
        // that batch. The CLI flags the result as an error although every tool result is recorded.
        cutAtStop =
          value?.type === "result" &&
          value.subtype === "success" &&
          value.is_error === true &&
          value.stop_reason === "tool_use" &&
          value.terminal_reason === "hook_stopped";
        const msg = cutAtStop ? { ...value, is_error: false, result: "" } : value;
        if (!interactive) this.#observeSdkTasks(msg);
        const resultAt = msg?.type === "result" ? Date.now() : null;
        if (interactive && resultAt !== null) {
          const order = quotaSampleOrder();
          const rate = await q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET?.();
          const windows = usageWindows(rate, resultAt);
          const reading = { windows, observed_at_ms: windows.length ? resultAt : null, stale: !windows.length };
          if (windows.length) this.#publishQuota(reading, order);
          if (p.quotaRunId) {
            this.#turnQuotaSamples.set(p.quotaRunId, {
              ...reading,
              sample_order: order.toString(),
              run_id: p.quotaRunId,
              boundary_at_ms: resultAt,
            });
            if (this.#turnQuotaSamples.size > 32)
              this.#turnQuotaSamples.delete(this.#turnQuotaSamples.keys().next().value);
          }
        } else if (
          !interactive &&
          p.legacyQuotaResultPoll &&
          ((msg?.type === "system" && msg.subtype === "init") || msg?.type === "result")
        ) {
          await this.queryUsage(msg.type === "result");
        } else if (!interactive && p.pollQuota && msg?.type === "system" && msg.subtype === "init") {
          void this.queryUsage();
        }
        const accepted = !control || (await control.frame(msg, confirmFirstTeamOffer));
        if (this.#turnGeneration !== turnGen) break;
        if (accepted) {
          const start = msg?.type === "stream_event" && msg.event?.type === "message_start" && msg.event.message;
          if (
            !control?.candidate &&
            confirmFirstTeamOffer &&
            !msg.parent_tool_use_id &&
            start?.id &&
            start.model !== "<synthetic>" &&
            msg.session_id &&
            (!p.sessionId || msg.session_id === p.sessionId)
          ) {
            const confirm = confirmFirstTeamOffer;
            confirmFirstTeamOffer = undefined;
            await confirm();
            if (this.#turnGeneration !== turnGen) break;
          }
          const recording = team?.frame(msg);
          if (recording) {
            await recording;
            if (this.#turnGeneration !== turnGen) break;
          }
          if (startupTimer) clearTimeout(startupTimer);
          // The batch hook is a dispatch barrier, not a transcript commit. Report
          // a boundary end only on the matching successful SDK result.
          const boundaryEnd =
            resultAt !== null &&
            requestedStop &&
            !this.activeTurn?.interrupted &&
            msg.subtype === "success" &&
            msg.is_error === false &&
            msg.stop_reason === "tool_use";
          // The next turn resumes this native session: wait until the stopped
          // batch's tool results are on disk, or say explicitly that they are not.
          if (boundaryEnd && !(await this.#awaitBatchTranscript(stoppedBatch))) {
            this.emit("warning", {
              code: "BATCH_TRANSCRIPT_UNCONFIRMED",
              message: "Stopped tool batch was not confirmed in the native transcript before resume",
              details: { timeout_ms: this.batchTranscriptTimeoutMs },
            });
          }
          if (this.#turnGeneration !== turnGen) break;
          this.#handleStreamMessage(boundaryEnd ? { ...msg, harness_batch_boundary_end: true } : msg);
        }
        if (resultAt !== null) {
          receivedResult = true;
          this.#lastSdkCost = msg.total_cost_usd ?? 0;
          this.#lastSdkModelUsage = msg.modelUsage ?? {};
          if (!interactive && accepted && p.quotaRunId) {
            detached = true;
            this.#sampleResultQuota(p.quotaRunId, resultAt, q, frames, inputQueue, abortController);
            return;
          }
          inputQueue.end();
        }
      }
    } catch (error) {
      abortController.abort();
      try {
        const closing = q.close?.();
        if (interactive) await closing;
      } catch {
        /* preserve original error */
      }
      throw error;
    } finally {
      if (startupTimer) clearTimeout(startupTimer);
      if (!detached) inputQueue.end();
    }

    if (this.#turnGeneration !== turnGen) {
      return;
    }
    if (
      !receivedResult &&
      !this.activeTurn?.resultEvent &&
      this.state !== SessionState.STOPPING &&
      !this.activeTurn?.interrupted
    ) {
      if (interactive)
        throw new BridgeError("PTY_EOF_WITHOUT_RESULT", "Interactive Claude CLI ended without a result event");
      throw new BridgeError("SDK_EOF_WITHOUT_RESULT", "Agent SDK stream ended without a result event");
    }
  }

  /** True once every tool_result of the stopped batch is in a complete transcript tail. */
  async #awaitBatchTranscript(batch) {
    const ids = (batch?.tool_calls ?? []).map((c) => c?.tool_use_id).filter(Boolean);
    const file =
      batch?.transcript_path ||
      this.transcriptPath ||
      (this.transcriptResolver ? this.transcriptResolver(batch?.session_id || this.sessionId, this.cwd) : null);
    if (!file || !ids.length) return false;
    const deadline = Date.now() + this.batchTranscriptTimeoutMs;
    const seen = new Set();
    let offset = 0,
      inode;
    for (;;) {
      try {
        const handle = await fs.promises.open(file, "r");
        try {
          const stat = await handle.stat();
          if (stat.ino !== inode || stat.size < offset) {
            inode = stat.ino;
            offset = 0;
            seen.clear();
          }
          if (stat.size > offset) {
            const bytes = Buffer.alloc(stat.size - offset);
            const { bytesRead } = await handle.read(bytes, 0, bytes.length, offset);
            const complete = bytes.subarray(0, bytesRead).lastIndexOf(10) + 1;
            offset += complete;
            for (const line of bytes.toString("utf8", 0, complete).split("\n")) {
              if (!line.includes("tool_result")) continue;
              let row;
              try {
                row = JSON.parse(line);
              } catch {
                continue;
              }
              const content = row?.type === "user" && Array.isArray(row.message?.content) ? row.message.content : [];
              for (const block of content) if (block?.type === "tool_result") seen.add(block.tool_use_id);
            }
            if (offset === stat.size && ids.every((id) => seen.has(id))) return true;
          }
        } finally {
          await handle.close();
        }
      } catch {
        /* not created yet */
      }
      if (Date.now() >= deadline) return false;
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  async #executeCliTurn(p, turnGen) {
    const args = buildCliArgs({
      model: p.model,
      systemPrompt: p.systemPrompt,
      mcpConfigPath: p.mcpConfigPath,
      effort: p.effort,
      maxThinkingTokens: p.maxThinkingTokens,
      resume: p.sessionId || undefined,
      resumeSessionAt: p.resumeSessionAt || undefined,
      resumeDropsTurn: p.resumeDropsTurn,
      allowedTools: p.allowedTools,
      streamingInput: p.streamingInput,
      prompt: p.prompt,
    });

    const child = this.#cliSpawn(this.cliExecutable, args, {
      cwd: this.cwd,
      env: claudeProcessEnv({ ...process.env, ...LEAN_ENV, ...this.env, ...(p.env || {}) }, this.channel),
    });
    if (this.#turnGeneration !== turnGen) {
      try {
        child.kill?.();
      } catch {
        /* ignore */
      }
      return;
    }
    child._bridgeExited = false;
    this.#activeChild = child;

    child.stdout?.setEncoding?.("utf8");
    child.stderr?.setEncoding?.("utf8");

    await new Promise((resolve, reject) => {
      let stdoutBuf = "";
      let stderrBuf = "";
      let settled = false;
      const settleReject = (err) => {
        if (settled) return;
        settled = true;
        reject(err);
      };
      const settleResolve = () => {
        if (settled) return;
        settled = true;
        resolve();
      };

      const processLine = (line) => {
        if (this.#turnGeneration !== turnGen) return;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch (parseErr) {
          this.emitWarning("CLI_NON_JSON_STDOUT", `Ignored non-JSON stdout line: ${parseErr.message}`, {
            line: line.slice(0, 200),
          });
          return;
        }
        this.#handleStreamMessage(msg);
        if (msg?.type === "result" && child.stdin && !child.stdin.writableEnded) {
          child.stdin.end();
        }
      };

      if (child.stdout) {
        child.stdout.on("data", (chunk) => {
          if (settled) return;
          stdoutBuf += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
          let nl;
          while ((nl = stdoutBuf.indexOf("\n")) >= 0) {
            const line = stdoutBuf.slice(0, nl).trim();
            stdoutBuf = stdoutBuf.slice(nl + 1);
            if (!line) continue;
            try {
              processLine(line);
            } catch (streamErr) {
              settleReject(streamErr);
              return;
            }
          }
        });
      }

      if (child.stderr) {
        child.stderr.on("data", (chunk) => {
          stderrBuf += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
        });
      }

      if (p.streamingInput && child.stdin) {
        const initMsg = {
          type: "user",
          message: { role: "user", content: p.prompt },
          parent_tool_use_id: null,
          session_id: p.sessionId || "",
        };
        child.stdin.write(JSON.stringify(initMsg) + "\n");
      } else if (child.stdin && !child.stdin.writableEnded) {
        child.stdin.end();
      }

      child.on("error", (err) => settleReject(err));
      child.on("close", (code, signal) => {
        child._bridgeExited = true;
        if (settled) return;
        if (this.#turnGeneration !== turnGen) {
          settleResolve();
          return;
        }
        if (stdoutBuf.trim()) {
          try {
            processLine(stdoutBuf.trim());
          } catch (streamErr) {
            settleReject(streamErr);
            return;
          }
        }
        if (this.state === SessionState.STOPPING || this.activeTurn?.interrupted) {
          settleResolve();
          return;
        }
        if (code !== 0 && !this.activeTurn?.resultEvent) {
          settleReject(
            new BridgeError(
              "CLI_EXITED_NONZERO",
              `Claude CLI exited with code=${code} signal=${signal}: ${stderrBuf.slice(-300)}`,
              { code, signal, stderr: stderrBuf.slice(-400) },
            ),
          );
          return;
        }
        if (!this.activeTurn?.resultEvent) {
          settleReject(new BridgeError("CLI_EOF_WITHOUT_RESULT", "Claude CLI exited without a result event"));
          return;
        }
        settleResolve();
      });
    });
  }

  #handleStreamMessage(msg) {
    if (!msg || typeof msg !== "object") return;
    if (msg.type === "rate_limit_event") {
      if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1") return;
      const info = msg.rate_limit_info;
      const windows = rateLimitWindow(info);
      if (this.activeTurn && info?.status === "rejected" && !info.isUsingOverage) {
        const reset = windows.find((window) => window.id === info.rateLimitType)?.reset_at_ms;
        if (Number.isSafeInteger(reset) && reset > Date.now()) this.activeTurn.quotaResetAtMs = reset;
      }
      if (windows.length)
        this.#publishQuota({ windows, observed_at_ms: Date.now(), stale: false }, quotaSampleOrder(), true);
      return; // Raw SDK data must never enter persisted native items.
    }
    if (msg.type === "result" && msg.is_error && this.activeTurn?.quotaResetAtMs) {
      // Preserve only the normalized time on the terminal error, never raw SDK rate-limit metadata.
      msg = {
        ...msg,
        result: "Claude usage limit rejected: " + JSON.stringify({ reset_at_ms: this.activeTurn.quotaResetAtMs }),
      };
    }
    // Opt-in test evidence records only frame kinds/counts, never prompts or credentials.
    if (process.env.HARNESS_CLAUDE_EVENT_TRACE) {
      const event = msg.event ?? {};
      fs.appendFileSync(
        process.env.HARNESS_CLAUDE_EVENT_TRACE,
        JSON.stringify({
          at: Date.now(),
          type: msg.type,
          event: event.type,
          index: event.index,
          delta: event.delta?.type,
          textChars: event.delta?.text?.length ?? 0,
          thinkingChars: event.delta?.thinking?.length ?? 0,
          model: msg.message?.model ?? msg.model,
          modelUsage: msg.modelUsage ? Object.keys(msg.modelUsage) : undefined,
        }) + "\n",
      );
    }
    if (msg.session_id) {
      this.sessionId = msg.session_id;
    }

    if (this.activeTurn) {
      // A tool running for 30s emits a tool_progress heartbeat whose parent is the tool itself, not
      // an SDK child. Real children are caught by their Agent/Task call and their own messages.
      if (
        (msg.parent_tool_use_id && msg.type !== "tool_progress") ||
        (msg.type === "assistant" &&
          msg.message?.content?.some?.((b) => b?.type === "tool_use" && ["Agent", "Task"].includes(b.name)))
      ) {
        this.activeTurn.hotNested = true;
      }
      if (!msg.parent_tool_use_id && msg.type === "stream_event") {
        if (msg.event?.type === "message_start") this.activeTurn.hotMessageEnded = false;
        if (msg.event?.type === "message_stop") this.activeTurn.hotMessageEnded = true;
      }
    }
    if (!msg.parent_tool_use_id) {
      if (msg.type === "stream_event" && msg.event?.type === "message_start") {
        this.activeTurn?.recordCacheRequest(msg.event.message);
      } else if (msg.type === "assistant") {
        this.activeTurn?.recordCacheRequest(msg.message);
      }
    }

    if (msg.type === "assistant" && msg.message) {
      this.activeTurn?.recordAssistantMessage(msg);
      if (this.activeTurn && msg.message.model && msg.message.model !== "<synthetic>") {
        this.activeTurn.actualModel = msg.message.model;
      }
      // Match Rust's public checkpoint stream, including intermediate tool-closed UUIDs.
      const observed = this.activeTurn?.assistantUuids.at(-1);
      if (
        this.sessionId &&
        typeof msg.uuid === "string" &&
        msg.uuid.length > 0 &&
        observed?.uuid === msg.uuid &&
        observed.rewind_safe === true
      ) {
        let anchors = this.#stripProtectedAnchors.get(this.sessionId);
        if (!anchors) this.#stripProtectedAnchors.set(this.sessionId, (anchors = new Set()));
        anchors.add(msg.uuid);
      }
      const content = Array.isArray(msg.message.content) ? msg.message.content : [];
      for (const block of content) {
        if (block?.type === "tool_use") {
          this.pendingTools.onToolUse(block.id, block.name);
        }
      }
      if (this.pendingTools.hasOpenTools() && this.state === SessionState.REQUESTING) {
        this.transition(SessionState.GATED, "tool_use_opened");
      }
    } else if (msg.type === "user" && Array.isArray(msg.message?.content)) {
      this.activeTurn?.recordUserMessage(msg);
      for (const block of msg.message.content) {
        if (block?.type === "tool_result" && block.tool_use_id) {
          this.pendingTools.onToolResult(block.tool_use_id);
        }
      }
      if (!this.pendingTools.hasOpenTools() && this.state === SessionState.GATED) {
        this.transition(SessionState.REQUESTING, "tool_results_closed");
      }
    } else if (msg.type === "control_response" && msg.response?.request_id) {
      const reqId = msg.response.request_id;
      if (msg.response.subtype === "error") {
        const errMsg = msg.response.error || "Control request rejected";
        this.emitWarning("INTERRUPT_CONTROL_REJECTED", `Control request ${reqId} failed: ${errMsg}`, {
          request_id: reqId,
          response: msg.response,
        });
        this.pendingRequests.reject(reqId, new BridgeError("CONTROL_REQUEST_REJECTED", errMsg, { request_id: reqId }));
      } else {
        this.pendingRequests.resolve(reqId, msg.response);
      }
    } else if (msg.type === "result") {
      if (this.activeTurn) {
        this.activeTurn.resultEvent = msg;
      }
      this.pendingTools.clear();
      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, "result_received");
      }
    }

    this.emit("stream_message", msg);
  }

  #finalizeTurnSummary() {
    const turn = this.activeTurn;
    const usage = turn ? turn.summarizeUsage() : { perRequest: [], lastRequest: null, resultUsage: null };
    const { first, last } = turn?.cacheRequestBounds() ?? {};
    this.#lastCacheRequest = last;

    let cacheCheck = null;
    if (this.#pendingStripCacheCheck) {
      const baseline = this.#pendingStripCacheCheck;
      this.#pendingStripCacheCheck = null;
      // Pair usage and model from the same request, never a later tool-loop assistant or result total.
      const nextCacheRead = first?.cache_read ?? null;
      const model = first?.model;
      const incomparable =
        !model || !baseline.model
          ? "model identity missing"
          : model !== baseline.model
            ? "model changed"
            : this.sessionId !== baseline.sessionId
              ? "native session changed"
              : turn?.systemFingerprint !== baseline.systemFingerprint
                ? "system prefix changed"
                : !turn?.startedAt || turn.startedAt < baseline.atMs || Date.now() - baseline.atMs > 240000
                  ? "cache comparison window expired"
                  : nextCacheRead === null
                    ? "first request cache usage missing"
                    : null;
      cacheCheck = incomparable
        ? {
            checked: false,
            comparable: false,
            degrade: false,
            reason: `不可比较 / Incomparable: ${incomparable}`,
            nextCacheRead,
            baseline: baseline.prevCacheRead || baseline.prevCacheWrite,
          }
        : verifyPostStripCacheHit({
            prevCacheRead: baseline.prevCacheRead,
            prevCacheWrite: baseline.prevCacheWrite,
            nextCacheRead,
            minCacheableTokens: this.capabilities.min_cacheable_prefix_tokens,
            fixedDeltaTokens: CLAUDE_FIXED_OVERHEAD.resumeFixedDeltaTokens,
          });
      if (cacheCheck.degrade) {
        const strikes = this.#tailStripGuard.strikes + 1;
        this.#setTailStripGuard({ strikes, cooldown_turns_remaining: strikes === 1 ? TAIL_STRIP_COOLDOWN_TURNS : 0 });
        this.emitWarning("TAIL_STRIP_CACHE_MISS_DEGRADED", cacheCheck.reason, {
          ...cacheCheck,
          tail_strip_guard: this.#tailStripGuard,
        });
      }
    } else if (turn?.resultEvent && this.#tailStripGuard.cooldown_turns_remaining > 0) {
      const remaining = this.#tailStripGuard.cooldown_turns_remaining - 1;
      this.#setTailStripGuard({ strikes: 1, cooldown_turns_remaining: remaining });
      if (remaining === 0) {
        this.emitWarning("TAIL_STRIP_RESTORED", "Tail strip restored after three turns without stripping", {
          tail_strip_guard: this.#tailStripGuard,
        });
      }
    }

    const summary = {
      turn_id: turn?.turnId || null,
      model: turn?.actualModel ?? turn?.requestedModel,
      at_ms: Date.now(),
      system_fingerprint: turn?.systemFingerprint,
      session_id: this.sessionId,
      is_error: Boolean(turn?.resultEvent?.is_error),
      ...(this.channel !== INTERACTIVE &&
      this.#lastSdkOptions &&
      turn?.resultEvent &&
      !turn.resultEvent.is_error &&
      !turn.interrupted
        ? { cache_baseline_available: true }
        : {}),
      ...(turn?.resultEvent?.harness_batch_boundary_end ? { batch_boundary_end: true } : {}),
      ...(this.channel === INTERACTIVE && turn?.interrupted ? { interrupted: true } : {}),
      stop_reason: turn?.resultEvent?.stop_reason ?? null,
      result_text: turn?.resultEvent?.result ?? null,
      usage,
      cache_check: cacheCheck,
      ...(this.#tailStripGuard.strikes ? { tail_strip_guard: this.#tailStripGuard } : {}),
      assistant_uuids: turn?.assistantUuids || [],
      last_assistant_uuid: turn?.lastAssistantUuid || null,
      safe_rewind_anchor: turn?.safeRewindAnchor || null,
    };
    if (summary.session_id) {
      let anchors = this.#stripProtectedAnchors.get(summary.session_id);
      if (!anchors) this.#stripProtectedAnchors.set(summary.session_id, (anchors = new Set()));
      for (const observed of summary.assistant_uuids) {
        if (observed.rewind_safe === true && typeof observed.uuid === "string" && observed.uuid.length > 0) {
          anchors.add(observed.uuid);
        }
      }
    }
    this.lastTurnSummary = summary;
    this.endHotGate("turn_completed");
    this.activeTurn = null;
    if (cacheCheck) this.emit("tail_strip_cache_check", cacheCheck);
    this.emit("turn_completed", summary);
    return summary;
  }

  async steer(content) {
    if (this.channel === INTERACTIVE)
      throw new BridgeError(
        "PTY_STEER_UNAVAILABLE",
        "Interactive CLI does not accept in-flight steer; stop the turn and submit a new message",
      );
    if (this.state !== SessionState.REQUESTING && this.state !== SessionState.GATED) {
      throw new BridgeError("INVALID_STATE_FOR_STEER", `Cannot steer in state=${this.state}`, {
        state: this.state,
      });
    }
    if (this.#activeInputQueue && !this.#activeInputQueue.ended) {
      if (this.activeTurn?.windowTransition)
        throw new BridgeError("HANDOFF_IN_PROGRESS", "Context window is switching; retry steer shortly");
      if (this.activeTurn) this.activeTurn.windowSteered = true;
      this.#activeInputQueue.pushUserText(content, this.sessionId || "");
      this.emit("steered", { transport: "sdk", content_length: String(content).length });
      return { queued: true, transport: "sdk", turn_id: this.activeTurn?.turnId || null };
    }
    if (this.#activeChild?.stdin && !this.#activeChild.stdin.writableEnded) {
      const frame = {
        type: "user",
        message: { role: "user", content: String(content) },
        parent_tool_use_id: null,
        session_id: this.sessionId || "",
      };
      this.#activeChild.stdin.write(JSON.stringify(frame) + "\n");
      this.emit("steered", { transport: "cli", content_length: String(content).length });
      return { queued: true, transport: "cli", turn_id: this.activeTurn?.turnId || null };
    }
    throw new BridgeError("NO_ACTIVE_INPUT_STREAM", "No active input stream to steer");
  }

  async interrupt(reason = "user_interrupt") {
    if (this.state !== SessionState.REQUESTING && this.state !== SessionState.GATED) {
      throw new BridgeError("INVALID_STATE_FOR_INTERRUPT", `Cannot interrupt in state=${this.state}`, {
        state: this.state,
      });
    }
    if (this.activeTurn) {
      this.endHotGate(reason);
      this.activeTurn.interrupted = true;
    }
    this.emit("interrupt_requested", { reason, turn_id: this.activeTurn?.turnId || null });

    if (this.#activeQuery && typeof this.#activeQuery.interrupt === "function") {
      const receipt = await this.#activeQuery.interrupt();
      return { interrupted: true, transport: this.channel === INTERACTIVE ? "cli" : "sdk", receipt: receipt ?? null };
    }
    if (this.#activeChild?.stdin && !this.#activeChild.stdin.writableEnded) {
      const reqId = `int-${crypto.randomBytes(4).toString("hex")}`;
      const { promise: ackPromise } = this.pendingRequests.add(reqId, {
        subtype: "interrupt",
        turn_id: this.activeTurn?.turnId || null,
      });
      const timer = setTimeout(() => {
        if (this.pendingRequests.has(reqId)) {
          this.emitWarning("INTERRUPT_CONTROL_TIMEOUT", `Timed out waiting for control_response for ${reqId}`, {
            request_id: reqId,
          });
          this.pendingRequests.reject(reqId, new BridgeError("CONTROL_REQUEST_TIMEOUT", `Interrupt timeout: ${reqId}`));
        }
      }, this.interruptTimeoutMs);
      timer.unref?.();

      ackPromise.finally(() => clearTimeout(timer)).catch(() => {});

      const ctrl = {
        type: "control_request",
        request_id: reqId,
        request: { subtype: "interrupt" },
      };
      this.#activeChild.stdin.write(JSON.stringify(ctrl) + "\n");
      return { interrupted: true, transport: "cli", request_id: reqId, ack_promise: ackPromise };
    }
    throw new BridgeError("NO_ACTIVE_STREAM_TO_INTERRUPT", "No active query or child process to interrupt");
  }

  async stripTail(params = {}) {
    const assertStripIdle = () => {
      if (
        this.state !== SessionState.IDLE ||
        this.#activeReader ||
        this.#activeChild ||
        this.#activeQuery ||
        this.pendingTools.hasOpenTools()
      ) {
        throw new StripForbiddenError(
          `Tail strip forbidden: state=${this.state}, activeReader=${this.#activeReader}, openTools=${this.pendingTools.hasOpenTools()}`,
          {
            state: this.state,
            activeReader: this.#activeReader,
            activeChild: Boolean(this.#activeChild),
            activeQuery: Boolean(this.#activeQuery),
            hasOpenTools: this.pendingTools.hasOpenTools(),
          },
        );
      }
    };
    assertStripIdle();

    if (!this.capabilities.can_tail_strip_thinking || !this.enableThinkingTailStrip) {
      throw new BridgeError("TAIL_STRIP_DISABLED", "Tail thinking strip is disabled or degraded for this session", {
        can_tail_strip_thinking: this.capabilities.can_tail_strip_thinking,
      });
    }

    // The old query may still be draining quota/tail frames on this transcript.
    // Wait up to a bounded timeout for pending drains to complete instead of immediately skipping.
    if (this.#quotaDrains.size) {
      const drainTimeoutMs = params.drain_timeout_ms ?? params.drainTimeoutMs ?? 2500;
      await this.#awaitQuotaDrains(drainTimeoutMs);
      assertStripIdle();
      if (!this.capabilities.can_tail_strip_thinking || !this.enableThinkingTailStrip) {
        throw new BridgeError("TAIL_STRIP_DISABLED", "Tail thinking strip is disabled or degraded for this session", {
          can_tail_strip_thinking: this.capabilities.can_tail_strip_thinking,
        });
      }
      if (this.#quotaDrains.size) return { changed: false, reason: "quota_query_draining" };
    }
    const targetPath =
      params.transcript_path ||
      params.transcriptPath ||
      this.transcriptPath ||
      (this.transcriptResolver ? this.transcriptResolver(params.session_id || this.sessionId, this.cwd) : null);

    if (!targetPath) {
      throw new BridgeError("TRANSCRIPT_PATH_REQUIRED", "transcript_path is required for tail strip");
    }

    const protectedUuids = [
      ...(Array.isArray(params.protected_uuids) ? params.protected_uuids : []),
      // Published intermediate checkpoints must remain executable after stripping too.
      ...(this.#stripProtectedAnchors.get(params.session_id || this.sessionId) || []),
      this.lastTurnSummary?.safe_rewind_anchor,
    ].filter(Boolean);

    try {
      const result = this.#stripTailFn(targetPath, {
        guard: {
          state: this.state,
          activeProcess: this.#activeChild,
          activeQuery: this.#activeQuery,
          hasOpenTools: this.pendingTools.hasOpenTools(),
        },
        backupDir: params.backup_dir ?? this.backupDir,
        dryRun: Boolean(params.dry_run),
        fsOps: params.fsOps || this.#fsOps,
        verifyHook: params.verifyHook || null,
        beforeRenameHook: params.beforeRenameHook || null,
        protectedUuids,
        maxBackups: params.max_backups,
      });

      if (result.changed && !params.dry_run) {
        const lastReq = this.#lastCacheRequest;
        if (lastReq && this.lastTurnSummary) {
          this.#pendingStripCacheCheck = {
            model: lastReq.model,
            sessionId: this.lastTurnSummary.session_id,
            atMs: this.lastTurnSummary.at_ms,
            systemFingerprint: this.lastTurnSummary.system_fingerprint,
            prevCacheRead: lastReq.cache_read ?? 0,
            prevCacheWrite: lastReq.cache_write ?? 0,
          };
        }
        this.emit("tail_stripped", result);
      }
      return result;
    } catch (err) {
      if (err instanceof StripVerificationError) {
        if (err.details?.skippedRestoreDueToConcurrentAppend) {
          this.emitWarning("TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND", err.message, err.details);
        } else {
          this.emitWarning("TAIL_STRIP_VERIFICATION_FAILED_RESTORED", err.message, err.details);
        }
      } else if (err instanceof StripConcurrentWriteError) {
        this.emitWarning("TAIL_STRIP_CONCURRENT_MODIFICATION", err.message, err.details);
      }
      throw err;
    }
  }

  stop(reason = "shutdown") {
    this.endHotGate(reason);
    if (this.#stopPromise) return this.#stopPromise;
    if (this.state === SessionState.CLOSED) return Promise.resolve({ state: this.state });
    const promise = Promise.resolve().then(() => this.#stopOwned(reason, promise));
    this.#stopPromise = promise;
    // An old completion must never clear a newer stop's promise.
    const clear = () => {
      if (this.#stopPromise === promise) this.#stopPromise = null;
    };
    promise.then(clear, clear);
    return promise;
  }

  async #stopOwned(reason, promise) {
    const initGen = ++this.#initGeneration;
    const turnGen = ++this.#turnGeneration;
    const child = this.#activeChild;
    const query = this.#activeQuery;
    const queue = this.#activeInputQueue;
    const abort = this.#activeAbortController;
    const owns = () =>
      this.#initGeneration === initGen &&
      this.#turnGeneration === turnGen &&
      this.#activeChild === child &&
      this.#activeQuery === query &&
      this.#activeInputQueue === queue &&
      this.#activeAbortController === abort;
    if (this.state !== SessionState.STOPPING) this.transition(SessionState.STOPPING, reason);
    for (const close of Array.from(this.#quotaDrains.keys())) close();
    this.#turnQuotaSamples.clear();
    try {
      abort?.abort();
    } catch {
      /* ignore */
    }
    try {
      queue?.end();
    } catch {
      /* ignore */
    }
    try {
      const closed = query?.close?.();
      if (this.channel === INTERACTIVE) await closed;
    } catch (error) {
      if (this.channel === INTERACTIVE && owns()) {
        this.transition(SessionState.FAILED, "pty_exit_unconfirmed");
        throw error;
      }
    }
    if (!owns()) return { state: this.state };
    if (child) {
      const result = await this.#terminateActiveChildAndWait(child, owns);
      if (!owns()) return { state: this.state };
      if (!result.exited) {
        this.transition(SessionState.FAILED, "child_exit_unconfirmed");
        const err = new BridgeError(
          "CHILD_FORCE_KILL_UNCONFIRMED",
          "Child exit not confirmed; process handle retained",
        );
        this.#rejectIdleWaiters(err);
        this.pendingRequests.rejectAll(err);
        throw err;
      }
    }
    this.#activeReader = false;
    this.#activeQuery = null;
    this.#activeChild = null;
    this.#activeInputQueue = null;
    this.#activeAbortController = null;
    this.pendingTools.clear();
    const err = new BridgeError("SESSION_STOPPED", "Session stopped: " + reason);
    this.pendingRequests.rejectAll(err);
    this.#rejectIdleWaiters(err);
    // Release before Closed observers can synchronously restart the session.
    if (this.#stopPromise === promise) this.#stopPromise = null;
    this.transition(SessionState.CLOSED, reason);
    return { state: SessionState.CLOSED };
  }

  getStatus() {
    return {
      state: this.state,
      session_id: this.sessionId,
      turn_id: this.activeTurn?.turnId || null,
      preferred_transport: this.preferredTransport,
      capabilities: { ...this.capabilities },
      selfcheck: this.selfcheck,
      pending: {
        requests: this.pendingRequests.list(),
        open_tools: this.pendingTools.listOpen(),
      },
      last_turn_summary: this.lastTurnSummary,
      // Idle is published before the iterator's finally and the quota tail may
      // outlive it. A pending strip check belongs to the next real request.
      hot_replace_ready:
        this.state === SessionState.IDLE &&
        !this.#activeReader &&
        !this.#activeQuery &&
        !this.#activeChild &&
        !this.#stopPromise &&
        !this.#quotaPromise &&
        !this.#quotaDrains.size &&
        !this.#probePromise &&
        !this.#pendingStripCacheCheck &&
        !this.#liveSdkTasks.size &&
        !this.pendingTools.hasOpenTools() &&
        !this.pendingRequests.list().length,
    };
  }
}
