// One query of the Agent SDK, from its first prompt to its result. A turn that changes its context window has several.

import { INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";
import { asksForTitles, buildSdkOptions, queryEnv } from "./launch-options.mjs";
import { AsyncInputQueue } from "./pending.mjs";
import { quotaSampleOrder, usageWindows } from "./quota.mjs";
import { SessionState } from "./states.mjs";
import { teamUpdates } from "./team-updates.mjs";
import { PLAIN_IMAGES } from "./tool-images.mjs";
import { waitForToolResults } from "./transcript.mjs";

const CANDIDATE_START_MS = 90_000;
export const TITLES_REFUSED = "THINKING_TITLES_REFUSED";
const STOP = { continue: false, stopReason: "Harness user input waiting at a completed tool batch" };

export class SdkSegment {
  #session;
  #p;
  #run;
  #isCurrent;
  #control; // of the context window, or null
  #quota;
  #tasks;
  #onMessage;
  #interactive;
  #team;
  #teamTail = "";
  #confirmTeamOffer; // to call when the model has seen the offered updates
  #prompt;
  #input;
  #query;
  #abort = new AbortController();
  #startTimer = null;
  #stoppedBatch = null; // the batch of tool calls after which the turn has to end
  #cutAtStop = false;
  #hasResult = false;
  #titlesOpen = false; // titles were asked for, and the model has not answered yet
  #detached = false; // the reading of the usage goes on after the turn

  constructor(session, p, { run, isCurrent, control = null, quota, tasks, onMessage }) {
    this.#session = session;
    this.#p = p;
    this.#run = run;
    this.#isCurrent = isCurrent;
    this.#control = control;
    this.#quota = quota;
    this.#tasks = tasks;
    this.#onMessage = onMessage;
    this.#interactive = session.channel === INTERACTIVE;
    this.#prompt = p.prompt;
  }

  /** `run` holds the query in the meantime, so that a steer, an interrupt and a stop find it. */
  async execute({ loadQuery, executable }) {
    const session = this.#session;
    const openQuery = this.#interactive ? session.interactiveQuery : await loadQuery();
    if (!this.#isCurrent()) return;
    if (!this.#interactive) this.#team = this.#teamUpdates();
    if (this.#team && (this.#control?.candidate || this.#p.teamResume || this.#p.teamRoot || this.#p.offerTeam)) {
      await this.#offerTeamUpdates();
      if (!this.#isCurrent() || session.activeTurn?.interrupted) return;
    }
    this.#input = new AsyncInputQueue(this.#prompt, this.#p.sessionId || "");
    if (this.#control?.candidate) this.#startTimer = setTimeout(() => this.#abort.abort(), CANDIDATE_START_MS);
    this.#query = this.#open(openQuery, executable());
    if (!this.#isCurrent()) {
      clearTimeout(this.#startTimer);
      this.#input.end();
      try {
        this.#abort.abort();
        this.#query?.close?.();
      } catch {
        /* ignore */
      }
      return;
    }
    this.#run.abort = this.#abort;
    this.#run.input = this.#input;
    this.#run.query = this.#query;
    await this.#read();
    if (this.#detached || !this.#isCurrent()) return;
    const turn = session.activeTurn;
    if (this.#hasResult || turn?.resultEvent || turn?.interrupted || session.state === SessionState.STOPPING) return;
    if (this.#interactive)
      throw new BridgeError("PTY_EOF_WITHOUT_RESULT", "Interactive Claude CLI ended without a result event");
    throw new BridgeError("SDK_EOF_WITHOUT_RESULT", "Agent SDK stream ended without a result event");
  }

  #teamUpdates() {
    return teamUpdates(
      this.#p.teamUpdatesEndpoint,
      this.#hostToken(),
      (code, text) => this.#session.emitWarning(code, text),
      (work) => this.#session.hot.hostCall(work),
    );
  }

  #hostToken() {
    return this.#p.mcpServers?.harness?.env?.HARNESS_MCP_TOKEN;
  }

  async #offerTeamUpdates() {
    const update = await this.#team.offer("offer_window");
    if (!update) return;
    this.#teamTail = "\n\n" + update.text;
    this.#prompt = Array.isArray(this.#prompt)
      ? [...this.#prompt, { type: "text", text: this.#teamTail }]
      : this.#prompt + this.#teamTail;
    this.#confirmTeamOffer = () => this.#team.sent(update.through);
  }

  #open(openQuery, executable) {
    const session = this.#session;
    const p = this.#p;
    const options = buildSdkOptions({
      cwd: session.cwd,
      model: p.model,
      systemPrompt: p.systemPrompt,
      mcpServers: p.mcpServers,
      effort: p.effort,
      maxThinkingTokens: p.maxThinkingTokens,
      resume: p.sessionId || undefined,
      resumeSessionAt: p.resumeSessionAt || undefined,
      pathToClaudeCodeExecutable: executable,
      allowedTools: p.allowedTools,
      env: queryEnv(session.env, p.env, this.#control),
      channel: session.channel,
      titles: !session.titlesRefused,
      abortController: this.#abort,
      ...(!this.#interactive && {
        hooks: {
          ...this.#control?.hooks,
          PostToolUse: [PLAIN_IMAGES],
          PostToolBatch: [{ hooks: [(input) => this.#afterBatch(input)] }],
        },
      }),
      stderr: (chunk) => {
        if (!this.#detached && chunk?.trim()) session.emit("stderr", { text: chunk });
      },
    });
    if (this.#interactive) return openQuery({ prompt: this.#prompt, options });
    this.#titlesOpen = asksForTitles(options);
    // The keep-alive of the cache has to send exactly these options again, only without the hooks of this turn.
    const { hooks: _hooks, ...cacheOptions } = options;
    session.cache.remember(cacheOptions);
    this.#control?.captureFirstRequest?.(this.#prompt, Buffer.byteLength(this.#teamTail));
    const staysOpen = p.streamingInput || p.quotaRunId;
    return openQuery({ prompt: staysOpen ? this.#input : this.#prompt, options });
  }

  /** After every finished batch of tool calls, before the model gets the results. */
  async #afterBatch(input) {
    if (input?.agent_id) return {}; // the batch of a subagent
    const decision = await this.#decideAfterBatch(input);
    // With this answer the model also gets every message that has arrived so far.
    this.#session.activeTurn?.messagesAreRead();
    return decision;
  }

  async #decideAfterBatch(input) {
    const session = this.#session;
    // The deployment failed twice: there is no server that could answer a question.
    if (session.activeTurn?.hotVerdict?.terminate) return session.hot.holdBatch(session.activeTurn, {});
    const control = this.#control;
    if (await this.#userInputWaits()) return this.#stopAt(input, STOP);
    let decision = control ? await control.afterBatch(input, () => this.#userInputWaits()) : {};
    if (decision.continue === false) return control.budgetExhausted ? this.#stopAt(input, decision) : decision;
    if (control && (await this.#userInputWaits())) return this.#stopAt(input, STOP);
    const active = () => this.#isCurrent() && !session.activeTurn?.interrupted;
    if (this.#team && active()) decision = await this.#team.append(decision, input);
    const turn = session.activeTurn;
    const held = turn?.hotGate || turn?.hotVerdict;
    return held && active() && !turn.windowTransition ? session.hot.holdBatch(turn, decision) : decision;
  }

  #stopAt(batch, decision) {
    this.#stoppedBatch = batch ?? {};
    return decision;
  }

  /** Whether the user wrote something that has to start the next turn now. */
  async #userInputWaits() {
    const session = this.#session;
    const turn = session.activeTurn;
    const active = () =>
      this.#isCurrent() && turn && turn === session.activeTurn && !turn.interrupted && !turn.windowTransition;
    const token = this.#hostToken();
    if (!active() || !this.#p.inputBoundaryEndpoint || !token) return false;
    try {
      const res = await fetch(this.#p.inputBoundaryEndpoint, {
        headers: { "x-harness-mcp-token": token },
        signal: AbortSignal.timeout(1000),
      });
      return res.ok && (await res.json()).waiting === true && active();
    } catch {
      return false; // Without an answer the input waits for the end of the turn, as usual.
    }
  }

  async #read() {
    try {
      // Leaving a for-await loop would close the SDK, and the reading of the usage still needs it.
      const frames = this.#query[Symbol.asyncIterator]();
      while (true) {
        const { value, done } = await frames.next().catch((error) => {
          if (this.#cutAtStop) return { done: true }; // the error of the result that was settled below, once more
          throw error;
        });
        if (done || !this.#isCurrent() || !(await this.#onFrame(value, frames))) break;
      }
    } catch (error) {
      this.#abort.abort();
      try {
        const closing = this.#query.close?.();
        if (this.#interactive) await closing;
      } catch {
        /* preserve original error */
      }
      throw error;
    } finally {
      clearTimeout(this.#startTimer);
      if (!this.#detached) this.#input.end();
    }
  }

  /** Returns false when the turn needs no more frames of this query. */
  async #onFrame(value, frames) {
    const session = this.#session;
    const p = this.#p;
    if (this.#titlesOpen) this.#checkTitles(value);
    this.#cutAtStop = isCutAtStop(value);
    const msg = this.#cutAtStop ? { ...value, is_error: false, result: "" } : value;
    const resultAt = msg?.type === "result" ? Date.now() : null;
    if (this.#interactive) {
      if (resultAt !== null) await this.#readUsageOfCli(resultAt);
    } else {
      this.#tasks.observe(msg);
      if (p.pollQuota && msg?.type === "system" && msg.subtype === "init") void session.queryUsage();
    }

    const accepted = !this.#control || (await this.#control.frame(msg, this.#confirmTeamOffer));
    if (!this.#isCurrent()) return false;
    if (accepted) {
      if (this.#answersTeamOffer(msg)) {
        const confirm = this.#confirmTeamOffer;
        this.#confirmTeamOffer = undefined;
        await confirm();
        if (!this.#isCurrent()) return false;
      }
      const recording = this.#team?.frame(msg);
      if (recording) {
        await recording;
        if (!this.#isCurrent()) return false;
      }
      clearTimeout(this.#startTimer);
      // The hook only asked for the stop. The result says whether the turn really ended at that batch.
      const boundaryEnd = resultAt !== null && this.#endedAtBatch(msg);
      if (boundaryEnd && !(await this.#batchIsRecorded())) {
        session.emitWarning(
          "BATCH_TRANSCRIPT_UNCONFIRMED",
          "Stopped tool batch was not confirmed in the native transcript before resume",
          { timeout_ms: session.batchTranscriptTimeoutMs },
        );
      }
      if (!this.#isCurrent()) return false;
      this.#onMessage(boundaryEnd ? { ...msg, harness_batch_boundary_end: true } : msg);
    }
    if (resultAt === null) return true;

    this.#hasResult = true;
    session.cache.recordResult(msg);
    if (!this.#interactive && accepted && p.quotaRunId) {
      this.#detached = true;
      this.#quota.sampleAtEnd(p.quotaRunId, resultAt, {
        query: this.#query,
        frames,
        input: this.#input,
        abortController: this.#abort,
        onFrame: (frame) => this.#tasks.observe(frame),
      });
      return false;
    }
    this.#input.end();
    return true;
  }

  /**
   * Titles are a beta that some organizations and gateways do not have. What they answer names no fixed reason, so the
   * turn asks once more without titles after any refusal of its first request.
   */
  #checkTitles({ type, event, message }) {
    if (type === "stream_event" && event?.type === "message_start") this.#titlesOpen = false;
    if (type !== "assistant" || message?.model !== "<synthetic>") return;
    const text = message.content?.find?.((block) => block?.type === "text")?.text ?? "";
    if (!/^API Error: 4(?:00|22)\b/.test(text)) return;
    this.#session.titlesRefused = true;
    throw new BridgeError(TITLES_REFUSED, text);
  }

  /** The interactive CLI shows its usage only in the status line of a finished turn. */
  async #readUsageOfCli(resultAt) {
    const order = quotaSampleOrder();
    const rate = await this.#query.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET?.();
    const windows = usageWindows(rate, resultAt);
    const reading = { windows, observed_at_ms: windows.length ? resultAt : null, stale: !windows.length };
    if (windows.length) this.#quota.publish(reading, order);
    const run_id = this.#p.quotaRunId;
    if (run_id)
      this.#quota.remember(run_id, { ...reading, sample_order: order.toString(), run_id, boundary_at_ms: resultAt });
  }

  /** The first answer of the model after a prompt with team updates. A candidate confirms them itself. */
  #answersTeamOffer(msg) {
    if (this.#control?.candidate || !this.#confirmTeamOffer || msg.parent_tool_use_id) return false;
    const start = msg.type === "stream_event" && msg.event?.type === "message_start" && msg.event.message;
    if (!start?.id || start.model === "<synthetic>" || !msg.session_id) return false;
    return !this.#p.sessionId || msg.session_id === this.#p.sessionId;
  }

  #endedAtBatch(msg) {
    return (
      this.#stoppedBatch !== null &&
      !this.#session.activeTurn?.interrupted &&
      msg.subtype === "success" &&
      msg.is_error === false &&
      msg.stop_reason === "tool_use"
    );
  }

  /** The next turn resumes this conversation: every result of the stopped batch has to be in the transcript. */
  #batchIsRecorded() {
    const session = this.#session;
    const batch = this.#stoppedBatch;
    const file =
      batch.transcript_path ||
      session.transcriptPath ||
      session.transcriptResolver?.(batch.session_id || session.sessionId, session.cwd);
    const ids = (batch.tool_calls ?? []).map((call) => call?.tool_use_id).filter(Boolean);
    return waitForToolResults(file, ids, session.batchTranscriptTimeoutMs);
  }
}

/**
 * Our hook stopped the CLI after a finished batch, but the connection had dropped behind that batch. The CLI calls the
 * result an error, although it has recorded every tool result.
 */
function isCutAtStop(value) {
  return (
    value?.type === "result" &&
    value.subtype === "success" &&
    value.is_error === true &&
    value.stop_reason === "tool_use" &&
    value.terminal_reason === "hook_stopped"
  );
}
