// Claude 订阅桥接会话控制器：严格 8 状态机、单一代际锁、安全异步清理、SDK 优先 + CLI 备用闪回。
// Claude bridge session controller: strict 8-state FSM, single generation lock, awaited child-tree cleanup, SDK-first + CLI-fallback rewind.

import crypto from "node:crypto";
import fs from "node:fs";
import { ActiveRun } from "./active-run.mjs";
import { CacheKeepalive } from "./cache-keepalive.mjs";
import { claudeChannel, INTERACTIVE } from "./channel.mjs";
import { terminateChild } from "./child-process.mjs";
import { runCliTurn, spawnCli } from "./cli-turn.mjs";
import { BridgeError } from "./errors.mjs";
import { windowClient } from "./handoff.mjs";
import { HotGate } from "./hot-gate.mjs";
import { createInteractiveQuery, preparePtyPrompt } from "./interactive-query.mjs";
import {
  buildCliArgs,
  buildDefaultCapabilities,
  buildSdkOptions,
  CLAUDE_FIXED_OVERHEAD,
  LEAN_CLI_BASELINE,
  LEAN_ENV,
  LEAN_SDK_BASELINE,
} from "./launch-options.mjs";
import { BackgroundTasks, PendingRequestTracker, ToolGateTracker, TurnTracker } from "./pending.mjs";
import { QuotaSampler, UNKNOWN_QUOTA } from "./quota-sampler.mjs";
import { SdkSegment } from "./sdk-segment.mjs";
import { runSelfCheck, safeResolveClaudeExecutable } from "./selfcheck.mjs";
import { ALLOWED_TRANSITIONS, InvalidStateTransitionError, SessionState } from "./states.mjs";
import { StreamEvents } from "./stream-events.mjs";
import { TailStrip } from "./tail-strip.mjs";
import { hasRewindAnchor } from "./transcript.mjs";
import { validPrompt } from "./user-content.mjs";
import { WindowedTurn } from "./window-switch.mjs";

async function defaultSdkQueryLoader() {
  const mod = await import("@anthropic-ai/claude-agent-sdk");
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
    this.#quota = new QuotaSampler({
      emit: (frame) => this.emit("quota", frame),
      minMs: options.quotaMinIntervalMs,
      backoffMaxMs: options.quotaBackoffMaxMs,
    });
    this.cache = new CacheKeepalive(this, {
      quota: this.#quota,
      loadQuery: () => this.#loadSdkQuery(),
      executable: () => this.#resolvedSdkExecutable(),
      isReading: () => this.#run.reading,
    });
    this.#sdkQuery = options.sdkQuery || null;
    this.#sdkQueryLoader = options.sdkQueryLoader || defaultSdkQueryLoader;
    this.#sdkModuleLoader = options.sdkModuleLoader || null;
    this.#sdkInspector = options.sdkInspector || null;
    this.#cliRunner = options.cliRunner || null;
    this.#cliSpawn = options.cliSpawn || spawnCli;
    this.#taskkillSpawn = options.taskkillSpawn;
    this.#selfCheckFn = options.selfCheckFn || runSelfCheck;
    this.#fsOps = options.fsOps || fs;
    this.tailStrip = new TailStrip(this, {
      run: this.#run,
      quota: this.#quota,
      stripFile: options.stripTailFn,
      fsOps: this.#fsOps,
    });
    this.#events = new StreamEvents(this, { quota: this.#quota });

    this.#initGeneration = 0;
  }

  /** Asks the running query for the usage of the account, if the last time is long enough ago. */
  async queryUsage() {
    return this.#quota.poll(this.#run.query);
  }

  async queryUsageFrame() {
    await this.queryUsage();
    return this.#quota.frame();
  }

  /** The reading at the end of this run; without a run id, one of this moment. */
  async sampleUsage(runId) {
    if (typeof runId === "string") return this.#quota.sampleOf(runId);
    if (this.channel === INTERACTIVE)
      throw new BridgeError(
        "PTY_FRESH_QUOTA_UNAVAILABLE",
        "Interactive CLI can report quota only from a completed turn status line",
      );
    if (!this.selfcheck?.sdk?.available) return UNKNOWN_QUOTA;
    return this.#quota.fresh(async (prompt, abortController) => {
      const query = await this.#loadSdkQuery();
      if (abortController.signal.aborted) return null;
      return query({
        prompt,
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
    });
  }

  async #loadSdkQuery() {
    return this.#sdkQuery || this.#sdkQueryLoader();
  }

  #resolvedSdkExecutable() {
    return this.cliExecutable &&
      !/\.(cmd|bat)$/i.test(this.cliExecutable) &&
      (this.#explicitCliExecutable || this.#fsOps.existsSync(this.cliExecutable))
      ? this.cliExecutable
      : undefined;
  }
  hot = new HotGate(this);
  #emitEvent;
  #events;
  #quota;
  #tasks = new BackgroundTasks();
  #sdkQuery;
  #sdkQueryLoader;
  #sdkModuleLoader;
  #sdkInspector;
  #cliRunner;
  #cliSpawn;
  #taskkillSpawn;
  #selfCheckFn;
  #fsOps;
  #rawCliExecutable;
  #explicitCliExecutable;
  #cliResolutionError;
  #run = new ActiveRun();
  #initGeneration;
  #stopPromise = null;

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

  emitWarning(code, message, details = {}) {
    this.emit("warning", { code, message, details });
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
    return this.state;
  }

  #terminateChild(child, owns) {
    return terminateChild(child, {
      owns,
      taskkill: this.#taskkillSpawn,
      graceMs: this.killGraceTimeoutMs,
      warn: (code, message, details) => this.emitWarning(code, message, details),
    });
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
      this.tailStrip.reset();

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

  async sendTurn(params = {}) {
    await this.cache.settled();
    if (this.#run.reading) {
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
      if (params.resume_session_at)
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

    const resumeSessionAt = params.resume_session_at ?? null;
    const targetSessionId = params.session_id || this.sessionId;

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
        this.transcriptResolver?.(targetSessionId, this.cwd) ??
        (targetSessionId === this.sessionId ? this.transcriptPath : null);
      if (
        (this.sessionId && this.sessionId !== targetSessionId) ||
        !hasRewindAnchor(transcript, targetSessionId, resumeSessionAt)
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
    this.cache.forget();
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

    this.tailStrip.adopt(params.tail_strip_guard);

    const turnId = params.turn_id || crypto.randomUUID();
    const quotaRunId =
      params.poll_quota === true && typeof params.quota_run_id === "string" ? params.quota_run_id : null;
    if (quotaRunId) this.#quota.forget(quotaRunId);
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
      model: params.model ?? this.model,
      effort: params.effort,
      maxThinkingTokens: params.max_thinking_tokens,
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
    const isCurrent = this.#run.take();
    this.#run.reading = true;
    let retainChild = false;

    try {
      if (this.channel === INTERACTIVE || turnParams.transport === "sdk") {
        await this.#runSdkTurn(turnParams, isCurrent);
      } else if (turnParams.transport === "cli") {
        const window = windowClient(turnParams.contextHandoff, turnParams.mcpServers);
        if (window) {
          await window.call("degraded").catch(() => {});
          this.emitWarning("IN_TURN_HANDOFF_UNAVAILABLE", "Claude CLI transport: in-turn handoff is not enabled.");
        }
        if (isCurrent() && !this.activeTurn?.interrupted)
          await runCliTurn(this, turnParams, {
            run: this.#run,
            isCurrent,
            spawn: this.#cliSpawn,
            onMessage: (msg) => this.#events.take(msg),
          });
      } else {
        throw new BridgeError("NO_TRANSPORT_AVAILABLE", `Unsupported transport: ${turnParams.transport}`);
      }

      if (!isCurrent()) {
        return null;
      }

      if (this.state === SessionState.REQUESTING || this.state === SessionState.GATED) {
        this.transition(SessionState.DRAINING, "turn_stream_ended");
      }

      const summary = this.#events.endTurn();
      if (this.state === SessionState.DRAINING) {
        this.transition(SessionState.IDLE, "turn_completed");
      }
      return summary;
    } catch (cause) {
      let err = cause;
      if (!isCurrent()) {
        return null;
      }

      try {
        this.#run.abort?.abort();
      } catch {
        /* ignore */
      }
      try {
        this.#run.input?.end();
      } catch {
        /* ignore */
      }
      try {
        const closing = this.#run.query?.close?.();
        if (this.channel === INTERACTIVE) await closing;
      } catch {
        /* preserve original error */
      }
      if (this.#run.child) {
        const child = this.#run.child;
        const owns = () => isCurrent() && this.#run.child === child;
        const termination = await this.#terminateChild(child, owns);
        if (!owns()) return null;
        retainChild = !termination.exited;
        if (retainChild) {
          err = new BridgeError("CHILD_FORCE_KILL_UNCONFIRMED", "Child exit not confirmed; process handle retained");
          if (this.state !== SessionState.FAILED) this.transition(SessionState.FAILED, err.message);
        }
      }

      // 在清理过程中若代际已被 stop()/重启推进，放弃后续状态迁移
      if (!isCurrent()) {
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
      }
      throw err;
    } finally {
      if (isCurrent()) this.#run.release({ keepChild: retainChild });
    }
  }

  async #runSdkTurn(p, isCurrent) {
    const runSegment = (params, control) =>
      new SdkSegment(this, params, {
        run: this.#run,
        isCurrent,
        control,
        quota: this.#quota,
        tasks: this.#tasks,
        onMessage: (msg) => this.#events.take(msg),
      }).execute({
        loadQuery: () => this.#loadSdkQuery(),
        executable: () => (this.channel === INTERACTIVE ? this.cliExecutable : this.#resolvedSdkExecutable()),
      });
    if (this.channel === INTERACTIVE) return runSegment(p);
    const window = windowClient(p.contextHandoff, p.mcpServers, (work) => this.hot.hostCall(work));
    if (window) return new WindowedTurn(this, p, { window, isCurrent, runSegment }).run();
    if (p.contextHandoff?.after_turn)
      throw new BridgeError(
        "AUTO_HANDOFF_UNAVAILABLE",
        "Automatic context handoff requires a Harness window controller.",
      );
    if (p.contextHandoff?.safety_switch)
      throw new BridgeError(
        "SAFETY_HANDOFF_UNAVAILABLE",
        "Safety context handoff requires a Harness window controller.",
      );
    return runSegment(p);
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
    if (this.#run.input && !this.#run.input.ended) {
      if (this.activeTurn?.windowTransition)
        throw new BridgeError("HANDOFF_IN_PROGRESS", "Context window is switching; retry steer shortly");
      if (this.activeTurn) this.activeTurn.windowSteered = true;
      this.#run.input.pushUserText(content, this.sessionId || "");
      this.emit("steered", { transport: "sdk", content_length: String(content).length });
      return { queued: true, transport: "sdk", turn_id: this.activeTurn?.turnId || null };
    }
    if (this.#run.child?.stdin && !this.#run.child.stdin.writableEnded) {
      const frame = {
        type: "user",
        message: { role: "user", content: String(content) },
        parent_tool_use_id: null,
        session_id: this.sessionId || "",
      };
      this.#run.child.stdin.write(JSON.stringify(frame) + "\n");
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
      this.hot.end(reason);
      this.activeTurn.interrupted = true;
    }
    this.emit("interrupt_requested", { reason, turn_id: this.activeTurn?.turnId || null });

    if (this.#run.query && typeof this.#run.query.interrupt === "function") {
      const receipt = await this.#run.query.interrupt();
      return { interrupted: true, transport: this.channel === INTERACTIVE ? "cli" : "sdk", receipt: receipt ?? null };
    }
    if (this.#run.child?.stdin && !this.#run.child.stdin.writableEnded) {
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
      this.#run.child.stdin.write(JSON.stringify(ctrl) + "\n");
      return { interrupted: true, transport: "cli", request_id: reqId, ack_promise: ackPromise };
    }
    throw new BridgeError("NO_ACTIVE_STREAM_TO_INTERRUPT", "No active query or child process to interrupt");
  }

  stripTail(params) {
    return this.tailStrip.strip(params);
  }

  stop(reason = "shutdown") {
    this.hot.end(reason);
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
    const isCurrent = this.#run.take();
    const { child, query, input, abort } = this.#run;
    const owns = () => this.#initGeneration === initGen && isCurrent();
    if (this.state !== SessionState.STOPPING) this.transition(SessionState.STOPPING, reason);
    this.#quota.stop();
    try {
      abort?.abort();
    } catch {
      /* ignore */
    }
    try {
      input?.end();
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
      const result = await this.#terminateChild(child, owns);
      if (!owns()) return { state: this.state };
      if (!result.exited) {
        this.transition(SessionState.FAILED, "child_exit_unconfirmed");
        const err = new BridgeError(
          "CHILD_FORCE_KILL_UNCONFIRMED",
          "Child exit not confirmed; process handle retained",
        );
        this.pendingRequests.rejectAll(err);
        throw err;
      }
    }
    this.#run.release();
    this.pendingTools.clear();
    const err = new BridgeError("SESSION_STOPPED", "Session stopped: " + reason);
    this.pendingRequests.rejectAll(err);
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
        this.#run.empty &&
        !this.#stopPromise &&
        !this.#quota.polling &&
        !this.#quota.draining &&
        !this.cache.running &&
        !this.tailStrip.checkPending &&
        !this.#tasks.size &&
        !this.pendingTools.hasOpenTools() &&
        !this.pendingRequests.list().length,
    };
  }
}
