// Claude 订阅桥接会话控制器：严格 8 状态机、单流泵、SDK 优先 + CLI 备用闪回、默认关闭的 Idle 尾部剥离。
// Claude bridge session controller: strict 8-state FSM, single pump reader, SDK-first + CLI-fallback rewind, opt-in Idle tail strip.
import { spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import {
  AsyncInputQueue,
  PendingRequestTracker,
  ToolGateTracker,
  TurnTracker,
} from './pending.mjs';
import {
  StripForbiddenError,
  StripVerificationError,
  stripTailFile,
  verifyPostStripCacheHit,
} from './jsonl_strip.mjs';
import {
  assertDirectExecutable,
  resolveClaudeExecutable,
  runSelfCheck,
} from './selfcheck.mjs';

export const SessionState = Object.freeze({
  CLOSED: 'Closed',
  STARTING: 'Starting',
  IDLE: 'Idle',
  REQUESTING: 'Requesting',
  GATED: 'Gated',
  DRAINING: 'Draining',
  STOPPING: 'Stopping',
  FAILED: 'Failed',
  UNCERTAIN: 'Uncertain',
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
  [SessionState.STOPPING]: Object.freeze([
    SessionState.CLOSED,
    SessionState.FAILED,
    SessionState.UNCERTAIN,
  ]),
  [SessionState.FAILED]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
  [SessionState.UNCERTAIN]: Object.freeze([SessionState.STOPPING, SessionState.CLOSED]),
});

export class InvalidStateTransitionError extends Error {
  constructor(from, to, reason = '') {
    super(`Illegal state transition: ${from} -> ${to}${reason ? ` (${reason})` : ''}`);
    this.name = 'InvalidStateTransitionError';
    this.code = 'INVALID_STATE_TRANSITION';
    this.from = from;
    this.to = to;
    this.reason = reason;
  }
}

export class BridgeError extends Error {
  constructor(code, message, details = {}) {
    super(message);
    this.name = 'BridgeError';
    this.code = code;
    this.details = details;
  }
}

// --- 6.1 纯净初始化基线常量 / Section 6.1 Lean Initialization Baseline Constants ---

export const LEAN_ENV = Object.freeze({
  CLAUDE_CODE_DISABLE_CLAUDE_MDS: '1',
  CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1',
  CLAUDE_CODE_DISABLE_ATTACHMENTS: '1',
  CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: '1',
});

export const LEAN_SDK_BASELINE = Object.freeze({
  tools: Object.freeze([]),
  skills: Object.freeze([]),
  settingSources: Object.freeze(['project']),
  strictMcpConfig: true,
  permissionMode: 'dontAsk',
  allowedTools: Object.freeze(['mcp__harness__*']),
  extraArgs: Object.freeze({
    'disable-slash-commands': null,
    'no-chrome': null,
  }),
});

export const LEAN_CLI_BASELINE = Object.freeze([
  '--tools',
  '',
  '--disable-slash-commands',
  '--no-chrome',
  '--setting-sources',
  'project',
  '--strict-mcp-config',
  '--permission-mode',
  'dontAsk',
  '--allowedTools',
  'mcp__harness__*',
]);

export const CLAUDE_FIXED_OVERHEAD = Object.freeze({
  firstTurnFixedPrefixTokens: 870,
  resumeFixedDeltaTokens: 620,
  cacheTtlSecs: 3600,
});

const SAFE_ID_RE = /^[a-zA-Z0-9._:-]+$/;
const SAFE_MODEL_RE = /^[a-zA-Z0-9._:/-]+$/;
const PROTECTED_CLI_FLAGS = new Set([
  '--permission-mode',
  '--dangerously-skip-permissions',
  '--allow-dangerously-skip-permissions',
  '--allowedtools',
  '--allowed-tools',
  '--setting-sources',
  '--strict-mcp-config',
  '--tools',
]);

function assertSafeCliToken(name, value, pattern = SAFE_ID_RE) {
  if (typeof value !== 'string' || value.length === 0 || value.startsWith('-') || !pattern.test(value)) {
    throw new BridgeError('INVALID_ARGUMENT', `Unsafe CLI parameter for ${name}: ${String(value)}`, {
      parameter: name,
    });
  }
}

/**
 * 构造 SPEC 3.2 能力表默认字段（按架构决定 1：窗口内不剥离，尾部剥离默认 false）。
 * Build SPEC 3.2 RequestCapabilities defaults (Architecture Decision 1: tail strip defaults to false).
 */
export function buildDefaultCapabilities(overrides = {}) {
  return {
    supports_vision: true,
    supports_explicit_cache_breakpoints: false,
    lossless_thinking_switch: false,
    squash_strategy: 'ResumeSessionAt',
    can_strip_thinking_in_window: false,
    can_tail_strip_thinking: false,
    rewind_available: false,
    cache_ttl_secs: CLAUDE_FIXED_OVERHEAD.cacheTtlSecs,
    thinking_text_available: 'Never',
    thinking_counts_in_later_input: true,
    reports_cache_write: true,
    min_cacheable_prefix_tokens: 1024,
    ...overrides,
  };
}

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
    extraArgs: { ...LEAN_SDK_BASELINE.extraArgs, ...(extraArgs || {}) },
    env: { ...process.env, ...LEAN_ENV, ...env },
    ...rest,
  };

  if (model !== undefined && model !== null) opts.model = model;
  if (systemPrompt !== undefined && systemPrompt !== null) opts.systemPrompt = systemPrompt;
  if (effort !== undefined && effort !== null) opts.effort = effort;
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) opts.maxThinkingTokens = maxThinkingTokens;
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
    prompt = null,
    extraArgs = [],
  } = overrides;

  if (model !== undefined && model !== null) assertSafeCliToken('model', String(model), SAFE_MODEL_RE);
  if (resume !== undefined && resume !== null) assertSafeCliToken('resume', String(resume));
  if (resumeSessionAt !== undefined && resumeSessionAt !== null) {
    assertSafeCliToken('resumeSessionAt', String(resumeSessionAt));
  }
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) {
    assertSafeCliToken('resumeDropsTurn', String(resumeDropsTurn));
  }
  if (mcpConfigPath !== undefined && mcpConfigPath !== null) {
    if (typeof mcpConfigPath !== 'string' || mcpConfigPath.length === 0 || mcpConfigPath.startsWith('-')) {
      throw new BridgeError('INVALID_ARGUMENT', 'Unsafe CLI parameter for mcpConfigPath');
    }
  }
  if (effort !== undefined && effort !== null) {
    const validEfforts = new Set(['low', 'medium', 'high', 'xhigh', 'max']);
    const s = String(effort);
    if (!validEfforts.has(s) && !/^\d+$/.test(s)) {
      throw new BridgeError('INVALID_ARGUMENT', `Invalid effort level: ${s}`);
    }
  }

  const args = ['-p', '--output-format', 'stream-json', '--verbose'];
  if (streamingInput) {
    args.push('--input-format', 'stream-json');
  }

  for (let i = 0; i < LEAN_CLI_BASELINE.length; i++) {
    const token = LEAN_CLI_BASELINE[i];
    if (token === '--allowedTools' && allowedTools) {
      args.push('--allowedTools', allowedTools.join(','));
      i++;
      continue;
    }
    args.push(token);
  }

  if (mcpConfigPath) args.push('--mcp-config', mcpConfigPath);
  if (model) args.push('--model', model);
  if (systemPrompt) args.push('--system-prompt', systemPrompt);
  if (effort !== undefined && effort !== null) args.push('--effort', String(effort));
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) {
    const num = Number(maxThinkingTokens);
    if (!Number.isInteger(num) || num < 0) {
      throw new BridgeError('INVALID_ARGUMENT', `Invalid maxThinkingTokens: ${maxThinkingTokens}`);
    }
    args.push('--max-thinking-tokens', String(num));
  }
  if (resume) args.push('--resume', resume);
  if (resumeSessionAt) args.push('--resume-session-at', resumeSessionAt);
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) {
    args.push('--resume-drops-turn', resumeDropsTurn);
  }
  if (Array.isArray(extraArgs) && extraArgs.length > 0) {
    for (const item of extraArgs) {
      const s = String(item);
      const flagName = s.split('=')[0].toLowerCase();
      if (PROTECTED_CLI_FLAGS.has(flagName)) {
        throw new BridgeError('INVALID_ARGUMENT', `extraArgs cannot override baseline flag: ${flagName}`);
      }
      args.push(s);
    }
  }
  if (!streamingInput && typeof prompt === 'string') {
    args.push(prompt);
  }
  return args;
}

/**
 * 直接启动可执行文件（Windows 严禁经 cmd.exe 拼接参数，彻底避免参数注入）。
 * Direct executable spawn (forbids cmd.exe wrapper on Windows to prevent argument injection).
 */
function defaultCliSpawn(executable, args, options = {}) {
  assertDirectExecutable(executable);
  return spawn(executable, args, {
    ...options,
    shell: false,
    windowsHide: true,
  });
}

async function defaultSdkQueryLoader() {
  const mod = await import('@anthropic-ai/claude-agent-sdk');
  return mod.query;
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
    // 按 HANDOFF.md 架构决定 1：默认关闭窗口内/尾部改写 .jsonl，仅显式开启才启用实验性尾部剥离
    this.enableThinkingTailStrip = options.enableThinkingTailStrip ?? false;
    this.transcriptPath = options.transcriptPath || null;
    this.transcriptResolver = options.transcriptResolver || null;
    this.backupDir = options.backupDir || null;
    this.#explicitCliExecutable = Boolean(options.cliExecutable || process.env.CLAUDE_EXE);
    this.cliExecutable = resolveClaudeExecutable(options.cliExecutable);
    this.interruptTimeoutMs = options.interruptTimeoutMs ?? 5000;

    this.capabilities = buildDefaultCapabilities({
      can_tail_strip_thinking: false,
      thinking_counts_in_later_input: true,
    });
    this.selfcheck = null;
    this.preferredTransport = 'none';

    this.pendingRequests = new PendingRequestTracker();
    this.pendingTools = new ToolGateTracker();
    this.activeTurn = null;
    this.lastTurnSummary = null;

    this.#emitEvent = options.emitEvent || (() => {});
    this.#sdkQuery = options.sdkQuery || null;
    this.#sdkQueryLoader = options.sdkQueryLoader || defaultSdkQueryLoader;
    this.#sdkModuleLoader = options.sdkModuleLoader || null;
    this.#sdkInspector = options.sdkInspector || null;
    this.#cliRunner = options.cliRunner || null;
    this.#cliSpawn = options.cliSpawn || defaultCliSpawn;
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
    this.#turnGeneration = 0;
    this.#activeTurnGen = 0;
    this.#initGeneration = 0;
  }

  #emitEvent;
  #sdkQuery;
  #sdkQueryLoader;
  #sdkModuleLoader;
  #sdkInspector;
  #cliRunner;
  #cliSpawn;
  #selfCheckFn;
  #stripTailFn;
  #fsOps;
  #explicitCliExecutable;
  #activeReader;
  #activeQuery;
  #activeChild;
  #activeInputQueue;
  #activeAbortController;
  #pendingStripCacheCheck;
  #idleWaiters;
  #turnGeneration;
  #activeTurnGen;
  #initGeneration;

  emit(event, data = {}) {
    this.#emitEvent({
      type: 'event',
      event,
      session_id: this.sessionId,
      turn_id: this.activeTurn?.turnId || null,
      state: this.state,
      ts: Date.now(),
      data,
    });
  }

  emitWarning(code, message, details = {}) {
    this.emit('warning', { code, message, details });
  }

  transition(to, reason = '') {
    const from = this.state;
    const allowed = ALLOWED_TRANSITIONS[from];
    if (!allowed || !allowed.includes(to)) {
      const err = new InvalidStateTransitionError(from, to, reason);
      this.emit('error', {
        code: err.code,
        message: err.message,
        fatal: false,
        details: { from, to, reason },
      });
      throw err;
    }
    this.state = to;
    this.emit('state_changed', { from, to, reason });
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
      return Promise.reject(new BridgeError('SESSION_NOT_ACTIVE', `Session entered terminal state: ${this.state}`));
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
   * 初始化会话：先严格校验 Closed -> Starting 状态转换，再更新配置并自检，防并发 stop() 竞态。
   * Initialize session: validate Closed -> Starting BEFORE mutating config, guarding against concurrent stop().
   */
  async initialize(params = {}) {
    this.transition(SessionState.STARTING, 'initialize');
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
      if (params.cli_executable) {
        this.#explicitCliExecutable = true;
        this.cliExecutable = resolveClaudeExecutable(params.cli_executable);
      }
      if (params.enable_thinking_tail_strip !== undefined) {
        this.enableThinkingTailStrip = Boolean(params.enable_thinking_tail_strip);
      }

      const selfCheckOpts = {
        cliExecutable: this.cliExecutable,
        cwd: this.cwd,
        ...(this.#sdkModuleLoader ? { sdkModuleLoader: this.#sdkModuleLoader } : {}),
        ...(this.#sdkInspector ? { sdkInspector: this.#sdkInspector } : {}),
        ...(this.#cliRunner ? { cliRunner: this.#cliRunner } : {}),
      };
      const sc = await this.#selfCheckFn(selfCheckOpts);

      // 若自检等待期间外部调用了 stop()，严禁再把状态拉回 Idle 或 Failed
      if (this.state !== SessionState.STARTING || this.#initGeneration !== initGen) {
        throw new BridgeError('SESSION_STOPPED', `Session state changed to ${this.state} during initialization`);
      }

      this.selfcheck = sc;
      this.preferredTransport = sc.preferred_transport;
      const tailStripActive = Boolean(this.enableThinkingTailStrip && sc.can_tail_strip_thinking);
      this.capabilities = buildDefaultCapabilities({
        rewind_available: Boolean(sc.rewind_available),
        can_tail_strip_thinking: tailStripActive,
        thinking_counts_in_later_input: !tailStripActive,
      });

      for (const w of sc.warnings || []) {
        this.emitWarning(w.code, w.message, w.details || {});
      }

      this.transition(SessionState.IDLE, 'selfcheck_complete');
      return {
        state: this.state,
        session_id: this.sessionId,
        preferred_transport: this.preferredTransport,
        capabilities: { ...this.capabilities },
        selfcheck: this.selfcheck,
        baseline: {
          overhead: CLAUDE_FIXED_OVERHEAD,
          sdk_keys: Object.keys(LEAN_SDK_BASELINE),
          cli_flags: [...LEAN_CLI_BASELINE],
        },
      };
    } catch (err) {
      if (this.state === SessionState.STARTING && this.#initGeneration === initGen) {
        this.transition(SessionState.FAILED, `initialize_error: ${err.message}`);
        this.emit('error', {
          code: err.code || 'INITIALIZE_FAILED',
          message: err.message,
          fatal: true,
          details: {},
        });
      }
      throw err;
    }
  }

  /**
   * 入口严格要求 Idle（防止 Gated -> Requesting 旁路合法化），校验参数后再变更状态与字段。
   * Strictly requires Idle at entry (prevents Gated -> Requesting bypass), validates params before mutating state.
   */
  async sendTurn(params = {}) {
    if (this.#activeReader) {
      throw new BridgeError('READER_ALREADY_ACTIVE', 'Single stream reader already active');
    }
    if (this.state !== SessionState.IDLE) {
      const err = new InvalidStateTransitionError(
        this.state,
        SessionState.REQUESTING,
        'send_turn is only permitted from Idle'
      );
      this.emit('error', {
        code: err.code,
        message: err.message,
        fatal: false,
        details: { from: this.state, to: SessionState.REQUESTING, reason: 'send_turn' },
      });
      throw err;
    }

    const prompt = params.prompt;
    if (typeof prompt !== 'string' || prompt.length === 0) {
      throw new BridgeError('INVALID_ARGUMENT', 'sendTurn requires a non-empty string prompt');
    }

    const resumeSessionAt = params.resume_session_at || params.resumeSessionAt || null;
    const resumeDropsTurn = params.resume_drops_turn || params.resumeDropsTurn || undefined;
    const targetSessionId = params.session_id || params.sessionId || this.sessionId;

    if (resumeSessionAt) {
      if (!targetSessionId) {
        throw new BridgeError('INVALID_ARGUMENT', 'resume_session_at requires a non-empty session_id');
      }
      if (!this.capabilities.rewind_available) {
        this.emitWarning(
          'REWIND_UNAVAILABLE_DEGRADED',
          'Requested resume_session_at while rewind_available=false; degrading to window-handoff compaction only.',
          { resume_session_at: resumeSessionAt }
        );
        throw new BridgeError(
          'REWIND_UNAVAILABLE',
          'Rewind requested but rewind_available is false; use window handoff instead',
          { resume_session_at: resumeSessionAt, rewind_available: false }
        );
      }
    }

    if (this.preferredTransport === 'none') {
      throw new BridgeError('NO_TRANSPORT_AVAILABLE', 'Neither Agent SDK nor Claude CLI is available');
    }

    const transport = params.transport || this.preferredTransport;
    if (resumeSessionAt && this.selfcheck) {
      const sdkSupports = Boolean(this.selfcheck.sdk?.available && this.selfcheck.sdk?.resume_session_at_supported);
      const cliSupports = Boolean(this.selfcheck.cli?.available && this.selfcheck.cli?.resume_session_at_supported);
      if ((transport === 'sdk' && !sdkSupports) || (transport === 'cli' && !cliSupports)) {
        throw new BridgeError(
          'REWIND_UNAVAILABLE',
          `Explicit transport "${transport}" does not support rewind per self-check`,
          { transport, resume_session_at: resumeSessionAt }
        );
      }
    }

    const turnId = params.turn_id || crypto.randomUUID();
    this.pendingTools.clear();
    this.activeTurn = new TurnTracker({
      turnId,
      transport,
      resumeUsed: Boolean(resumeSessionAt),
      resumeSessionAt,
    });

    this.transition(SessionState.REQUESTING, `send_turn:${turnId}`);
    this.emit('turn_started', {
      turn_id: turnId,
      transport,
      model: params.model || this.model,
      rewind_used: Boolean(resumeSessionAt),
      resume_session_at: resumeSessionAt,
    });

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
      mcpServers: params.mcp_servers ?? this.mcpServers,
      mcpConfigPath: params.mcp_config_path ?? this.mcpConfigPath,
      allowedTools: params.allowed_tools ?? params.allowedTools,
      streamingInput: params.streaming_input ?? true,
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
    const turnGen = ++this.#turnGeneration;
    this.#activeTurnGen = turnGen;
    this.#activeReader = true;

    try {
      if (turnParams.transport === 'sdk') {
        await this.#executeSdkTurn(turnParams, turnGen);
      } else if (turnParams.transport === 'cli') {
        await this.#executeCliTurn(turnParams, turnGen);
      } else {
        throw new BridgeError('NO_TRANSPORT_AVAILABLE', `Unsupported transport: ${turnParams.transport}`);
      }

      if (this.#activeTurnGen !== turnGen) {
        return null;
      }

      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, 'turn_stream_ended');
      }

      const summary = this.#finalizeTurnSummary();
      if (this.state === SessionState.DRAINING) {
        this.transition(SessionState.IDLE, 'turn_completed');
      }
      return summary;
    } catch (err) {
      if (this.#activeTurnGen !== turnGen) {
        return null;
      }
      // 置空句柄前强行中止并终止底层 SDK query / CLI 子进程，防孤儿进程泄漏
      try {
        this.#activeAbortController?.abort();
      } catch { /* ignore */ }
      try {
        this.#activeInputQueue?.end();
      } catch { /* ignore */ }
      try {
        this.#activeQuery?.close?.();
      } catch { /* ignore */ }
      try {
        if (this.#activeChild && !this.#activeChild.killed) {
          this.#activeChild.kill();
        }
      } catch { /* ignore */ }

      this.pendingTools.clear();
      this.pendingRequests.rejectAll(err);

      if (this.state !== SessionState.STOPPING && this.state !== SessionState.CLOSED) {
        // 区分确定性前序失败 (Failed) 与有输出/工具/中断/提前EOF 的不确定态 (Uncertain)
        const deterministicCodes = new Set(['INVALID_ARGUMENT', 'NO_TRANSPORT_AVAILABLE', 'UNSAFE_EXECUTABLE']);
        const hasProgress = Boolean(
          this.activeTurn?.sawAnyOutput ||
          this.activeTurn?.sawToolUse ||
          this.activeTurn?.interrupted ||
          err?.code === 'SDK_EOF_WITHOUT_RESULT' ||
          err?.code === 'CLI_EOF_WITHOUT_RESULT'
        );
        const nextFault = !hasProgress && deterministicCodes.has(err?.code)
          ? SessionState.FAILED
          : SessionState.UNCERTAIN;

        if (this.state !== SessionState.FAILED && this.state !== SessionState.UNCERTAIN) {
          this.transition(nextFault, `turn_error: ${err.message}`);
        }
        this.emit('error', {
          code: err.code || 'TURN_EXECUTION_FAILED',
          message: err.message,
          fatal: true,
          details: { turn_id: turnParams.turnId, saw_tool_use: Boolean(this.activeTurn?.sawToolUse) },
        });
        this.#rejectIdleWaiters(err);
      }
      throw err;
    } finally {
      // 仅当回合代数匹配当前活跃代数时才清理锁，防旧回合 finally 清零新回合的 #activeReader
      if (this.#activeTurnGen === turnGen) {
        this.#activeReader = false;
        this.#activeQuery = null;
        this.#activeChild = null;
        this.#activeInputQueue = null;
        this.#activeAbortController = null;
      }
    }
  }

  async #executeSdkTurn(p, turnGen) {
    const queryFn = this.#sdkQuery || (await this.#sdkQueryLoader());
    const abortController = new AbortController();
    this.#activeAbortController = abortController;
    const inputQueue = new AsyncInputQueue(p.prompt, p.sessionId || '');
    this.#activeInputQueue = inputQueue;

    const resolvedCli =
      this.cliExecutable &&
      !/\.(cmd|bat)$/i.test(this.cliExecutable) &&
      (this.#explicitCliExecutable || this.#fsOps.existsSync(this.cliExecutable))
        ? this.cliExecutable
        : undefined;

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
      abortController,
      stderr: (chunk) => {
        if (chunk && chunk.trim()) {
          this.emit('stderr', { text: chunk });
        }
      },
    });

    const promptArg = p.streamingInput ? inputQueue : p.prompt;
    const q = queryFn({ prompt: promptArg, options: sdkOptions });
    this.#activeQuery = q;

    for await (const msg of q) {
      if (this.#activeTurnGen !== turnGen) {
        inputQueue.end();
        return;
      }
      this.#handleStreamMessage(msg);
      if (msg?.type === 'result') {
        inputQueue.end();
      }
    }
    inputQueue.end();

    if (this.#activeTurnGen !== turnGen) {
      return;
    }
    if (
      !this.activeTurn?.resultEvent &&
      this.state !== SessionState.STOPPING &&
      !this.activeTurn?.interrupted
    ) {
      throw new BridgeError('SDK_EOF_WITHOUT_RESULT', 'Agent SDK stream ended without a result event');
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
      env: { ...process.env, ...LEAN_ENV },
    });
    this.#activeChild = child;

    // 显式设置 UTF-8 解码器，防止多字节 UTF-8 字符跨 chunk 边界被截断成 U+FFFD
    child.stdout?.setEncoding?.('utf8');
    child.stderr?.setEncoding?.('utf8');

    await new Promise((resolve, reject) => {
      let stdoutBuf = '';
      let stderrBuf = '';
      let settled = false;
      const settleReject = (err) => {
        if (settled) return;
        settled = true;
        try {
          if (!child.killed) child.kill();
        } catch { /* ignore */ }
        reject(err);
      };
      const settleResolve = () => {
        if (settled) return;
        settled = true;
        resolve();
      };

      const processLine = (line) => {
        if (this.#activeTurnGen !== turnGen) return;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch (parseErr) {
          this.emitWarning('CLI_NON_JSON_STDOUT', `Ignored non-JSON stdout line: ${parseErr.message}`, {
            line: line.slice(0, 200),
          });
          return;
        }
        // #handleStreamMessage 独立于 JSON.parse 的 try/catch：状态机等异常必须中止回合落入故障态
        this.#handleStreamMessage(msg);
        if (msg?.type === 'result' && child.stdin && !child.stdin.writableEnded) {
          child.stdin.end();
        }
      };

      if (child.stdout) {
        child.stdout.on('data', (chunk) => {
          if (settled) return;
          stdoutBuf += typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8');
          let nl;
          while ((nl = stdoutBuf.indexOf('\n')) >= 0) {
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
        child.stderr.on('data', (chunk) => {
          stderrBuf += typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8');
        });
      }

      if (p.streamingInput && child.stdin) {
        const initMsg = {
          type: 'user',
          message: { role: 'user', content: p.prompt },
          parent_tool_use_id: null,
          session_id: p.sessionId || '',
        };
        child.stdin.write(JSON.stringify(initMsg) + '\n');
      } else if (child.stdin && !child.stdin.writableEnded) {
        child.stdin.end();
      }

      child.on('error', (err) => settleReject(err));
      child.on('close', (code, signal) => {
        if (settled) return;
        if (this.#activeTurnGen !== turnGen) {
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
              'CLI_EXITED_NONZERO',
              `Claude CLI exited with code=${code} signal=${signal}: ${stderrBuf.slice(-300)}`,
              { code, signal, stderr: stderrBuf.slice(-400) }
            )
          );
          return;
        }
        if (!this.activeTurn?.resultEvent) {
          settleReject(new BridgeError('CLI_EOF_WITHOUT_RESULT', 'Claude CLI exited without a result event'));
          return;
        }
        settleResolve();
      });
    });
  }

  #handleStreamMessage(msg) {
    if (!msg || typeof msg !== 'object') return;
    if (msg.session_id) {
      this.sessionId = msg.session_id;
    }

    if (msg.type === 'assistant' && msg.message) {
      this.activeTurn?.recordAssistantMessage(msg);
      const content = Array.isArray(msg.message.content) ? msg.message.content : [];
      for (const block of content) {
        if (block?.type === 'tool_use') {
          this.pendingTools.onToolUse(block.id, block.name);
        }
      }
      if (this.pendingTools.hasOpenTools() && this.state === SessionState.REQUESTING) {
        this.transition(SessionState.GATED, 'tool_use_opened');
      }
    } else if (msg.type === 'user' && Array.isArray(msg.message?.content)) {
      for (const block of msg.message.content) {
        if (block?.type === 'tool_result' && block.tool_use_id) {
          this.pendingTools.onToolResult(block.tool_use_id);
        }
      }
      if (!this.pendingTools.hasOpenTools() && this.state === SessionState.GATED) {
        this.transition(SessionState.REQUESTING, 'tool_results_closed');
      }
    } else if (msg.type === 'control_response' && msg.response?.request_id) {
      const reqId = msg.response.request_id;
      if (msg.response.subtype === 'error') {
        const errMsg = msg.response.error || 'Control request rejected';
        this.emitWarning('INTERRUPT_CONTROL_REJECTED', `Control request ${reqId} failed: ${errMsg}`, {
          request_id: reqId,
          response: msg.response,
        });
        this.pendingRequests.reject(reqId, new BridgeError('CONTROL_REQUEST_REJECTED', errMsg, { request_id: reqId }));
      } else {
        this.pendingRequests.resolve(reqId, msg.response);
      }
    } else if (msg.type === 'result') {
      if (this.activeTurn) {
        this.activeTurn.resultEvent = msg;
      }
      this.pendingTools.clear();
      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, 'result_received');
      }
    }

    this.emit('stream_message', msg);
  }

  #finalizeTurnSummary() {
    const turn = this.activeTurn;
    const usage = turn ? turn.summarizeUsage() : { perRequest: [], lastRequest: null, resultUsage: null };
    const nextCacheRead =
      usage.lastRequest?.cache_read ?? usage.resultUsage?.cache_read ?? 0;

    let cacheCheck = null;
    if (this.#pendingStripCacheCheck) {
      cacheCheck = verifyPostStripCacheHit({
        prevCacheRead: this.#pendingStripCacheCheck.prevCacheRead,
        prevCacheWrite: this.#pendingStripCacheCheck.prevCacheWrite,
        nextCacheRead,
        minCacheableTokens: this.capabilities.min_cacheable_prefix_tokens ?? 1024,
        fixedDeltaTokens: CLAUDE_FIXED_OVERHEAD.resumeFixedDeltaTokens,
      });
      this.#pendingStripCacheCheck = null;
      if (cacheCheck.degrade) {
        this.enableThinkingTailStrip = false;
        this.capabilities.can_tail_strip_thinking = false;
        this.capabilities.thinking_counts_in_later_input = true;
        this.emitWarning('TAIL_STRIP_CACHE_MISS_DEGRADED', cacheCheck.reason, cacheCheck);
      }
    }

    const summary = {
      turn_id: turn?.turnId || null,
      session_id: this.sessionId,
      is_error: Boolean(turn?.resultEvent?.is_error),
      result_text: turn?.resultEvent?.result ?? null,
      usage,
      cache_check: cacheCheck,
      assistant_uuids: turn?.assistantUuids || [],
      anchor_uuids: turn?.anchorUuids || [],
      last_assistant_uuid: turn?.lastAssistantUuid || null,
    };
    this.lastTurnSummary = summary;
    this.activeTurn = null;
    this.emit('turn_completed', summary);
    return summary;
  }

  async steer(content) {
    if (this.state !== SessionState.REQUESTING && this.state !== SessionState.GATED) {
      throw new BridgeError('INVALID_STATE_FOR_STEER', `Cannot steer in state=${this.state}`, {
        state: this.state,
      });
    }
    if (this.#activeInputQueue && !this.#activeInputQueue.ended) {
      this.#activeInputQueue.pushUserText(content, this.sessionId || '');
      this.emit('steered', { transport: 'sdk', content_length: String(content).length });
      return { queued: true, transport: 'sdk', turn_id: this.activeTurn?.turnId || null };
    }
    if (this.#activeChild?.stdin && !this.#activeChild.stdin.writableEnded) {
      const frame = {
        type: 'user',
        message: { role: 'user', content: String(content) },
        parent_tool_use_id: null,
        session_id: this.sessionId || '',
      };
      this.#activeChild.stdin.write(JSON.stringify(frame) + '\n');
      this.emit('steered', { transport: 'cli', content_length: String(content).length });
      return { queued: true, transport: 'cli', turn_id: this.activeTurn?.turnId || null };
    }
    throw new BridgeError('NO_ACTIVE_INPUT_STREAM', 'No active input stream to steer');
  }

  async interrupt(reason = 'user_interrupt') {
    if (this.state !== SessionState.REQUESTING && this.state !== SessionState.GATED) {
      throw new BridgeError('INVALID_STATE_FOR_INTERRUPT', `Cannot interrupt in state=${this.state}`, {
        state: this.state,
      });
    }
    if (this.activeTurn) {
      this.activeTurn.interrupted = true;
    }
    this.emit('interrupt_requested', { reason, turn_id: this.activeTurn?.turnId || null });

    if (this.#activeQuery && typeof this.#activeQuery.interrupt === 'function') {
      const receipt = await this.#activeQuery.interrupt();
      return { interrupted: true, transport: 'sdk', receipt: receipt ?? null };
    }
    if (this.#activeChild?.stdin && !this.#activeChild.stdin.writableEnded) {
      const reqId = `int-${crypto.randomBytes(4).toString('hex')}`;
      const { promise: ackPromise } = this.pendingRequests.add(reqId, {
        subtype: 'interrupt',
        turn_id: this.activeTurn?.turnId || null,
      });
      const timer = setTimeout(() => {
        if (this.pendingRequests.has(reqId)) {
          this.emitWarning('INTERRUPT_CONTROL_TIMEOUT', `Timed out waiting for control_response for ${reqId}`, {
            request_id: reqId,
          });
          this.pendingRequests.reject(reqId, new BridgeError('CONTROL_REQUEST_TIMEOUT', `Interrupt timeout: ${reqId}`));
        }
      }, this.interruptTimeoutMs);
      timer.unref?.();

      ackPromise
        .finally(() => clearTimeout(timer))
        .catch(() => { /* warning already emitted / session stopped */ });

      const ctrl = {
        type: 'control_request',
        request_id: reqId,
        request: { subtype: 'interrupt' },
      };
      this.#activeChild.stdin.write(JSON.stringify(ctrl) + '\n');
      return { interrupted: true, transport: 'cli', request_id: reqId, ack_promise: ackPromise };
    }
    throw new BridgeError('NO_ACTIVE_STREAM_TO_INTERRUPT', 'No active query or child process to interrupt');
  }

  stripTail(params = {}) {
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
        }
      );
    }

    if (!this.capabilities.can_tail_strip_thinking || !this.enableThinkingTailStrip) {
      throw new BridgeError(
        'TAIL_STRIP_DISABLED',
        'Tail thinking strip is disabled or degraded for this session',
        { can_tail_strip_thinking: this.capabilities.can_tail_strip_thinking }
      );
    }

    const targetPath =
      params.transcript_path ||
      params.transcriptPath ||
      this.transcriptPath ||
      (this.transcriptResolver ? this.transcriptResolver(params.session_id || this.sessionId, this.cwd) : null);

    if (!targetPath) {
      throw new BridgeError('TRANSCRIPT_PATH_REQUIRED', 'transcript_path is required for tail strip');
    }

    const protectedUuids = [
      ...(Array.isArray(params.protected_uuids) ? params.protected_uuids : []),
      this.lastTurnSummary?.last_assistant_uuid,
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
        const lastReq = this.lastTurnSummary?.usage?.lastRequest || this.lastTurnSummary?.usage?.resultUsage;
        if (lastReq) {
          this.#pendingStripCacheCheck = {
            prevCacheRead: lastReq.cache_read ?? 0,
            prevCacheWrite: lastReq.cache_write ?? 0,
          };
        }
        this.emit('tail_stripped', result);
      }
      return result;
    } catch (err) {
      if (err instanceof StripVerificationError) {
        this.emitWarning('TAIL_STRIP_VERIFICATION_FAILED_RESTORED', err.message, err.details);
      }
      throw err;
    }
  }

  async stop(reason = 'shutdown') {
    if (this.state === SessionState.CLOSED) {
      return { state: this.state };
    }
    this.#initGeneration++;
    this.#turnGeneration++;

    if (this.state !== SessionState.STOPPING) {
      this.transition(SessionState.STOPPING, reason);
    }

    try {
      this.#activeAbortController?.abort();
    } catch { /* ignore */ }
    this.#activeInputQueue?.end();
    if (this.#activeQuery && typeof this.#activeQuery.close === 'function') {
      try {
        this.#activeQuery.close();
      } catch { /* ignore */ }
    }
    if (this.#activeChild && !this.#activeChild.killed) {
      try {
        this.#activeChild.kill();
      } catch { /* ignore */ }
    }

    this.#activeReader = false;
    this.#activeQuery = null;
    this.#activeChild = null;
    this.#activeInputQueue = null;
    this.#activeAbortController = null;

    this.pendingTools.clear();
    this.pendingRequests.rejectAll(new BridgeError('SESSION_STOPPED', `Session stopped: ${reason}`));
    this.#rejectIdleWaiters(new BridgeError('SESSION_STOPPED', `Session stopped: ${reason}`));

    this.transition(SessionState.CLOSED, reason);
    return { state: this.state };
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
    };
  }
}
