// Claude 订阅桥接会话控制器：严格 8 状态机、单流泵、SDK 优先 + CLI 备用闪回、仅 Idle 边界尾部剥离。
// Claude bridge session controller: strict 8-state FSM, single pump reader, SDK-first + CLI-fallback rewind, Idle-only tail strip.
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
import { resolveClaudeExecutable, runSelfCheck } from './selfcheck.mjs';

/**
 * 严格 8 态会话状态枚举（第 8 态为故障终止态 Failed / Uncertain）。
 * Strict 8-state session enum (state #8 is fault terminal state Failed / Uncertain).
 */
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

/**
 * 合法状态转换矩阵 / Legal state transition table.
 */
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

/**
 * 构造 SPEC 3.2 能力表默认字段 / Build SPEC 3.2 RequestCapabilities defaults.
 */
export function buildDefaultCapabilities(overrides = {}) {
  return {
    supports_vision: true,
    supports_explicit_cache_breakpoints: false,
    lossless_thinking_switch: false,
    squash_strategy: 'ResumeSessionAt',
    can_strip_thinking_in_window: false,
    can_tail_strip_thinking: true,
    rewind_available: false,
    cache_ttl_secs: CLAUDE_FIXED_OVERHEAD.cacheTtlSecs,
    thinking_text_available: 'Never',
    thinking_counts_in_later_input: true,
    reports_cache_write: true,
    min_cacheable_prefix_tokens: 1024,
    ...overrides,
  };
}

/**
 * 基于纯净基线构造 Agent SDK Options / Build Agent SDK Options from lean baseline.
 */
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
  if (abortController) opts.abortController = abortController;
  if (stderr) opts.stderr = stderr;

  return opts;
}

/**
 * 基于纯净基线构造 CLI 参数列表 / Build claude CLI argv from lean baseline.
 */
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

  const args = ['-p', '--output-format', 'stream-json', '--verbose'];
  if (streamingInput) {
    args.push('--input-format', 'stream-json');
  }

  // 插入基线参数（支持覆写 allowedTools） / Append lean baseline flags
  for (let i = 0; i < LEAN_CLI_BASELINE.length; i++) {
    const token = LEAN_CLI_BASELINE[i];
    if (token === '--allowedTools' && allowedTools) {
      args.push('--allowedTools', allowedTools.join(','));
      i++; // skip default value
      continue;
    }
    args.push(token);
  }

  if (mcpConfigPath) args.push('--mcp-config', mcpConfigPath);
  if (model) args.push('--model', model);
  if (systemPrompt) args.push('--system-prompt', systemPrompt);
  if (effort) args.push('--effort', String(effort));
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) {
    args.push('--max-thinking-tokens', String(maxThinkingTokens));
  }
  if (resume) args.push('--resume', resume);
  if (resumeSessionAt) args.push('--resume-session-at', resumeSessionAt);
  if (resumeDropsTurn !== undefined && resumeDropsTurn !== null) {
    args.push('--resume-drops-turn', resumeDropsTurn);
  }
  if (Array.isArray(extraArgs) && extraArgs.length > 0) {
    args.push(...extraArgs);
  }
  if (!streamingInput && typeof prompt === 'string') {
    args.push(prompt);
  }
  return args;
}

function defaultCliSpawn(executable, args, options = {}) {
  const isCmd = process.platform === 'win32' && /\.(cmd|bat)$/i.test(executable);
  const cmd = isCmd ? (process.env.ComSpec || 'cmd.exe') : executable;
  const cmdArgs = isCmd ? ['/d', '/s', '/c', executable, ...args] : args;
  return spawn(cmd, cmdArgs, {
    ...options,
    shell: false,
    windowsHide: true,
  });
}

async function defaultSdkQueryLoader() {
  const mod = await import('@anthropic-ai/claude-agent-sdk');
  return mod.query;
}

/**
 * Claude 订阅桥接会话 / Claude subscription bridge session.
 */
export class ClaudeBridgeSession {
  constructor(options = {}) {
    this.state = SessionState.CLOSED;
    this.sessionId = options.sessionId || null;
    this.cwd = options.cwd || process.cwd();
    this.model = options.model || null;
    this.systemPrompt = options.systemPrompt || null;
    this.mcpServers = options.mcpServers || {};
    this.mcpConfigPath = options.mcpConfigPath || null;
    this.enableThinkingTailStrip = options.enableThinkingTailStrip ?? true;
    this.transcriptPath = options.transcriptPath || null;
    this.transcriptResolver = options.transcriptResolver || null;
    this.backupDir = options.backupDir || null;
    this.cliExecutable = resolveClaudeExecutable(options.cliExecutable);

    this.capabilities = buildDefaultCapabilities({
      can_tail_strip_thinking: this.enableThinkingTailStrip,
      thinking_counts_in_later_input: !this.enableThinkingTailStrip,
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
    this.#pendingStripCacheCheck = null;
    this.#idleWaiters = [];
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
  #activeReader;
  #activeQuery;
  #activeChild;
  #activeInputQueue;
  #pendingStripCacheCheck;
  #idleWaiters;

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

  /**
   * 严格执行 8 态转换：非法转换立即抛出 InvalidStateTransitionError 并发出错误事件，绝不静默。
   * Enforce strict 8-state transitions: throw InvalidStateTransitionError and emit error event on illegal transition.
   */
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
   * 初始化会话并执行启动自检（Closed -> Starting -> Idle）。
   * Initialize session and execute startup self-check (Closed -> Starting -> Idle).
   */
  async initialize(params = {}) {
    if (params.cwd) this.cwd = params.cwd;
    if (params.model) this.model = params.model;
    if (params.system_prompt !== undefined) this.systemPrompt = params.system_prompt;
    if (params.mcp_servers) this.mcpServers = params.mcp_servers;
    if (params.mcp_config_path !== undefined) this.mcpConfigPath = params.mcp_config_path;
    if (params.session_id) this.sessionId = params.session_id;
    if (params.transcript_path) this.transcriptPath = params.transcript_path;
    if (params.backup_dir !== undefined) this.backupDir = params.backup_dir;
    if (params.cli_executable) this.cliExecutable = resolveClaudeExecutable(params.cli_executable);
    if (params.enable_thinking_tail_strip !== undefined) {
      this.enableThinkingTailStrip = Boolean(params.enable_thinking_tail_strip);
    }

    this.transition(SessionState.STARTING, 'initialize');
    try {
      const selfCheckOpts = {
        cliExecutable: this.cliExecutable,
        ...(this.#sdkModuleLoader ? { sdkModuleLoader: this.#sdkModuleLoader } : {}),
        ...(this.#sdkInspector ? { sdkInspector: this.#sdkInspector } : {}),
        ...(this.#cliRunner ? { cliRunner: this.#cliRunner } : {}),
      };
      this.selfcheck = await this.#selfCheckFn(selfCheckOpts);
      this.preferredTransport = this.selfcheck.preferred_transport;
      this.capabilities = buildDefaultCapabilities({
        rewind_available: Boolean(this.selfcheck.rewind_available),
        can_tail_strip_thinking: Boolean(
          this.enableThinkingTailStrip && this.selfcheck.can_tail_strip_thinking
        ),
        thinking_counts_in_later_input: !(
          this.enableThinkingTailStrip && this.selfcheck.can_tail_strip_thinking
        ),
      });

      for (const w of this.selfcheck.warnings || []) {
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
      this.transition(SessionState.FAILED, `initialize_error: ${err.message}`);
      this.emit('error', {
        code: 'INITIALIZE_FAILED',
        message: err.message,
        fatal: true,
        details: {},
      });
      throw err;
    }
  }

  /**
   * 在唯一流读取器保护下启动新回合（Idle -> Requesting）。
   * Start a turn guarded by the single-reader invariant (Idle -> Requesting).
   */
  async sendTurn(params = {}) {
    if (this.#activeReader) {
      throw new BridgeError('READER_ALREADY_ACTIVE', 'Single stream reader already active');
    }
    if (this.state !== SessionState.IDLE) {
      // 触发严格状态机校验报错 / Trigger strict FSM error for illegal transition
      this.transition(SessionState.REQUESTING, 'send_turn');
    }

    const prompt = params.prompt;
    if (typeof prompt !== 'string' || prompt.length === 0) {
      throw new BridgeError('INVALID_ARGUMENT', 'sendTurn requires a non-empty string prompt');
    }

    const resumeSessionAt = params.resume_session_at || params.resumeSessionAt || null;
    const resumeDropsTurn = params.resume_drops_turn || params.resumeDropsTurn || undefined;
    const targetSessionId = params.session_id || params.sessionId || this.sessionId;

    if (resumeSessionAt && !this.capabilities.rewind_available) {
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

    if (this.preferredTransport === 'none') {
      throw new BridgeError('NO_TRANSPORT_AVAILABLE', 'Neither Agent SDK nor Claude CLI is available');
    }

    const transport = params.transport || this.preferredTransport;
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
    this.#activeReader = true;
    try {
      if (turnParams.transport === 'sdk') {
        await this.#executeSdkTurn(turnParams);
      } else if (turnParams.transport === 'cli') {
        await this.#executeCliTurn(turnParams);
      } else {
        throw new BridgeError('NO_TRANSPORT_AVAILABLE', `Unsupported transport: ${turnParams.transport}`);
      }

      // 确保进入 Draining 并返回 Idle / Ensure Draining -> Idle
      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, 'turn_stream_ended');
      }

      const summary = this.#finalizeTurnSummary();
      if (this.state === SessionState.DRAINING) {
        this.transition(SessionState.IDLE, 'turn_completed');
      }
      return summary;
    } catch (err) {
      this.#activeInputQueue?.end();
      this.#activeInputQueue = null;
      this.#activeQuery = null;
      this.#activeChild = null;
      this.pendingTools.clear();

      if (this.state !== SessionState.STOPPING && this.state !== SessionState.CLOSED) {
        const nextFault = this.activeTurn?.sawToolUse ? SessionState.UNCERTAIN : SessionState.UNCERTAIN;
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
      this.#activeReader = false;
      this.#activeQuery = null;
      this.#activeChild = null;
      this.#activeInputQueue = null;
    }
  }

  async #executeSdkTurn(p) {
    const queryFn = this.#sdkQuery || (await this.#sdkQueryLoader());
    const abortController = new AbortController();
    const inputQueue = new AsyncInputQueue(p.prompt, p.sessionId || '');
    this.#activeInputQueue = inputQueue;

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

    // 单一泵循环：持续排空 SDK 事件流直至结束，绝不在 Gate 处阻塞
    // Single pump loop: continuously drain SDK message stream until completion, never blocking on Gate
    for await (const msg of q) {
      this.#handleStreamMessage(msg);
      if (msg?.type === 'result') {
        inputQueue.end();
      }
    }
    inputQueue.end();
  }

  async #executeCliTurn(p) {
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

    await new Promise((resolve, reject) => {
      let stdoutBuf = '';
      let stderrBuf = '';

      if (child.stdout) {
        child.stdout.on('data', (chunk) => {
          stdoutBuf += String(chunk);
          let nl;
          while ((nl = stdoutBuf.indexOf('\n')) >= 0) {
            const line = stdoutBuf.slice(0, nl).trim();
            stdoutBuf = stdoutBuf.slice(nl + 1);
            if (!line) continue;
            try {
              const msg = JSON.parse(line);
              this.#handleStreamMessage(msg);
              if (msg?.type === 'result' && child.stdin && !child.stdin.writableEnded) {
                child.stdin.end();
              }
            } catch (parseErr) {
              this.emitWarning('CLI_NON_JSON_STDOUT', `Ignored non-JSON stdout line: ${parseErr.message}`, {
                line: line.slice(0, 200),
              });
            }
          }
        });
      }

      if (child.stderr) {
        child.stderr.on('data', (chunk) => {
          stderrBuf += String(chunk);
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

      child.on('error', (err) => reject(err));
      child.on('close', (code, signal) => {
        if (stdoutBuf.trim()) {
          try {
            const tailMsg = JSON.parse(stdoutBuf.trim());
            this.#handleStreamMessage(tailMsg);
          } catch { /* ignore trailing fragment */ }
        }
        if (this.state === SessionState.STOPPING || this.activeTurn?.interrupted) {
          resolve();
          return;
        }
        if (code !== 0 && !this.activeTurn?.resultEvent) {
          reject(
            new BridgeError(
              'CLI_EXITED_NONZERO',
              `Claude CLI exited with code=${code} signal=${signal}: ${stderrBuf.slice(-300)}`,
              { code, signal, stderr: stderrBuf.slice(-400) }
            )
          );
          return;
        }
        if (!this.activeTurn?.resultEvent) {
          reject(new BridgeError('CLI_EOF_WITHOUT_RESULT', 'Claude CLI exited without a result event'));
          return;
        }
        resolve();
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
      this.pendingRequests.resolve(msg.response.request_id, msg.response);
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
      last_assistant_uuid: turn?.lastAssistantUuid || null,
    };
    this.lastTurnSummary = summary;
    this.activeTurn = null;
    this.emit('turn_completed', summary);
    return summary;
  }

  /**
   * 回合进行中插话（仅 Requesting / Gated 允许，非阻塞写入）。
   * Mid-turn steer (allowed in Requesting / Gated, non-blocking write).
   */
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

  /**
   * 取消/中断当前回合（Requesting / Gated 允许，立即发控制请求不等待 Gate）。
   * Interrupt active turn (allowed in Requesting / Gated; non-blocking control signal).
   */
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
      const ctrl = {
        type: 'control_request',
        request_id: reqId,
        request: { subtype: 'interrupt' },
      };
      this.#activeChild.stdin.write(JSON.stringify(ctrl) + '\n');
      return { interrupted: true, transport: 'cli', request_id: reqId };
    }
    throw new BridgeError('NO_ACTIVE_STREAM_TO_INTERRUPT', 'No active query or child process to interrupt');
  }

  /**
   * 仅在 Idle 边界且进程/query 完全退出、无未闭合工具调用时执行尾部剥离。
   * Tail strip strictly at Idle boundary after process/query exit and with zero open tools.
   */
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

  /**
   * 停止会话并清理所有底层句柄（-> Stopping -> Closed）。
   * Stop session and clean up handles (-> Stopping -> Closed).
   */
  async stop(reason = 'shutdown') {
    if (this.state === SessionState.CLOSED) {
      return { state: this.state };
    }
    if (this.state !== SessionState.STOPPING) {
      this.transition(SessionState.STOPPING, reason);
    }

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
