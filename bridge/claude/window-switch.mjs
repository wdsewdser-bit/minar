// A turn that may change its context window: it goes on in a new conversation and stays one turn for the host.

import { BridgeError } from "./errors.mjs";
import { addUsage, declineReason, handoffPrompt, requestSample, transcriptTokens, WindowRejected } from "./handoff.mjs";
import { PROGRAM_TOOL, showPrograms } from "./program-pictures.mjs";

const COMMIT_ATTEMPTS = 3;
const GO_ON_IN_OLD_WINDOW =
  "Harness could not open a new context window. Continue the previous task in this window from the completed tool results. Do not repeat those calls.";
// The server gives the other channels the same words; a test there compares them with this file.
const NEED_LEDGER =
  "Ledger is stale. Call ledger_append with the latest progress, next_step and edit anchors, then immediately call context(action:new) yourself. Do not leave the switch for the user to confirm.";

// Starts the request that follows the rewrite of a batch; the model only has to see that there is one.
const GO_ON_WITH_PICTURES = "[harness] Go on.";

const batchContext = (additionalContext) => ({
  hookSpecificOutput: { hookEventName: "PostToolBatch", additionalContext },
});

export class WindowedTurn {
  #session;
  #p;
  #window;
  #isCurrent;
  #runSegment;
  #next;
  #candidate = null; // the plan of a window that the host has not activated yet
  #goesOn = false; // the next segment reads a transcript that was rewritten
  #usage = { split: false, before: null }; // of the windows that this turn has left

  constructor(session, p, { window, isCurrent, runSegment }) {
    this.#session = session;
    this.#p = p;
    this.#window = window;
    this.#isCurrent = isCurrent;
    this.#runSegment = runSegment;
    this.#next = { ...p, mcpServers: window.servers };
  }

  #active() {
    const turn = this.#session.activeTurn;
    return this.#isCurrent() && turn && !turn.interrupted;
  }

  async run() {
    await this.#window.call("enabled").catch(() => {});
    if (this.#active()) await this.#chooseFirstWindow();
    while (this.#active()) {
      const control = new WindowControl(this.#session, {
        window: this.#window,
        candidate: this.#candidate,
        systemPrompt: this.#next.systemPrompt,
        usage: this.#usage,
        active: () => this.#active(),
        programs: Boolean(this.#p.contextHandoff.draw_programs),
        goesOn: this.#goesOn,
      });
      this.#goesOn = false;
      try {
        await this.#runSegment(this.#next, control);
        await control.observed;
      } catch (error) {
        control.failed = error;
        if (control.committed || !this.#active()) throw error;
      } finally {
        control.letToolsRun(false);
      }
      if (!control.committed && control.candidateUsage && this.#isCurrent()) {
        // The rejected window has already asked the model once. That request is paid too.
        addToSplit(this.#usage, control.candidateUsage);
        this.#session.emit("window_usage", { usage: control.candidateUsage, rejected_candidate: true });
      }
      // After the durable ACK, subsequent segments (including rollback from a
      // later failed candidate and program-picture resumes) must use this
      // window's actual opening prefix, not the run's original one.
      if (control.candidate && control.committed) {
        this.#p = { ...this.#p, systemPrompt: this.#next.systemPrompt };
      }
      if (!this.#active()) {
        if (control.programs) await this.#window.call("drop_programs").catch(() => {});
        return;
      }
      if (control.programs) await this.#showPrograms(control.programs);
      else if (!control.committed) await this.#returnToOldWindow(control);
      else if (control.proposal) this.#startIn(control.proposal);
      else return;
    }
  }

  async #showPrograms(job) {
    let shown = 0;
    try {
      shown = await showPrograms({ ...job, timeoutMs: this.#session.batchTranscriptTimeoutMs });
    } catch (error) {
      this.#session.emitWarning("PROGRAM_PICTURES_SKIPPED", `Programs stay text: ${error.message}`);
    }
    // The window has not heard the rules that the server counts as said.
    if (!shown) await this.#window.call("drop_programs").catch(() => {});
    // The same conversation goes on, whether or not the rewrite worked: its tools have run.
    this.#candidate = null;
    this.#goesOn = true;
    this.#next = {
      ...this.#p,
      mcpServers: this.#window.servers,
      sessionId: job.native,
      resumeSessionAt: null,
      prompt: GO_ON_WITH_PICTURES,
      streamingInput: true,
      offerTeam: true, // the batch ended without them
    };
  }

  #startIn(candidate) {
    let prompt =
      candidate.include_images === false ? candidate.prompt : handoffPrompt(candidate.prompt, this.#p.prompt);
    if (candidate.pictures?.length) {
      const [first, ...attachments] = typeof prompt === "string" ? [{ type: "text", text: prompt }] : prompt;
      prompt = [first, ...candidate.pictures, ...attachments];
    }
    this.#candidate = candidate;
    this.#session.activeTurn.windowTransition = true;
    this.#next = {
      ...this.#p,
      mcpServers: this.#window.servers,
      sessionId: null,
      resumeSessionAt: null,
      // The host provides a fresh structured standing prefix. Old hosts or
      // inherited, unclassified prompts keep their existing behavior.
      systemPrompt: this.#p.contextHandoff.candidate_system_prompt ?? this.#p.systemPrompt,
      prompt,
      streamingInput: true,
    };
  }

  /** The window of the last turn, unless the host wants the turn to start in a new one. */
  async #chooseFirstWindow() {
    const { sessionId, resumeSessionAt, contextHandoff } = this.#p;
    if (contextHandoff.after_turn) {
      const plan = await this.#window.call("prepare_auto");
      this.#mustSwitch(
        { ...plan, automatic: true },
        "AUTO_HANDOFF_SKIPPED",
        "Automatic context handoff is no longer safe; the old window was not resumed.",
      );
    } else if (contextHandoff.safety_switch && sessionId) {
      // The provider's safety check refused the content of the old window. It would refuse it again.
      const plan = await this.#window.call("prepare_safety", { native: sessionId });
      this.#mustSwitch(
        { ...plan, safety: true },
        "SAFETY_HANDOFF_UNAVAILABLE",
        "Could not open a new window after a safety block; the old window was not resumed.",
      );
    } else if (contextHandoff.on_resume && sessionId && !resumeSessionAt) {
      await this.#switchFullWindow();
    }
  }

  #mustSwitch(plan, code, message) {
    if (!this.#active()) return;
    if (!plan.switch) throw declinedSwitch(code, message, plan);
    this.#startIn(plan);
  }

  /** A child whose window is already past the limit changes it before its first request. */
  async #switchFullWindow() {
    const native = this.#p.sessionId;
    const { cwd, env, transcriptPath, transcriptResolver } = this.#session;
    let tokens = this.#p.contextHandoff.resume_input_tokens;
    if (!Number.isSafeInteger(tokens) || tokens < 0) {
      // The host has no size for old conversations. The transcript has it.
      const own = native === this.#session.sessionId && transcriptPath?.endsWith(native + ".jsonl");
      const file = transcriptResolver?.(native, cwd) ?? (own ? transcriptPath : null);
      tokens = await transcriptTokens(native, { ...env, ...this.#p.env }, cwd, file);
    }
    if (!this.#active()) return;
    const plan = await this.#window.call("prepare_resume", { native, tokens }).catch(async (error) => {
      await this.#window.call("failed", { message: error.message, continuing_old_window: true }).catch(() => {});
      return null;
    });
    if (plan?.switch && this.#active()) this.#startIn({ ...plan, resume: true });
  }

  /** The candidate never became the window. Throws where the old window must not go on. */
  async #returnToOldWindow({ failed, ambiguous }) {
    const { automatic, safety, resume, old } = this.#candidate;
    const reason = failed?.message || "Candidate did not report a native model request";
    const tooLarge = failed?.code === "HANDOFF_PREFIX_TOO_LARGE";
    await this.#window
      .call("failed", {
        message: reason,
        code: failed?.code,
        continuing_old_window: !automatic && !safety && !ambiguous && !tooLarge,
      })
      .catch(() => {});
    if (tooLarge) throw failed;
    if (ambiguous) throw new BridgeError("HANDOFF_COMMIT_UNCERTAIN", reason);
    if (safety) throw new BridgeError("SAFETY_HANDOFF_FAILED", reason);
    if (automatic) throw new BridgeError("AUTO_HANDOFF_FAILED", reason);
    this.#next = { ...this.#p, mcpServers: this.#window.servers };
    // Before the first request of a resumed child the old window has not seen the new prompt yet: it gets that.
    if (!resume) Object.assign(this.#next, { sessionId: old, resumeSessionAt: null, prompt: GO_ON_IN_OLD_WINDOW });
    this.#candidate = null;
    this.#session.activeTurn.windowTransition = false;
  }
}

/** What the window controller of the host has to do with one segment of the turn. */
class WindowControl {
  #session;
  #window;
  #plan;
  #systemPrompt;
  #usage;
  #active;
  #ready;
  #seen = new Set();
  #request = null; // the last request of the model
  #firstRequest;
  letToolsRun = () => {};
  committed;
  ambiguous = false; // the host may have activated the window, but its answer was lost
  failed = null;
  candidateUsage = null;
  proposal = null; // the window to go on in after this segment
  budgetExhausted = false;
  programs = null; // the programs to show as pictures after this segment
  #draws;
  #goesOn;
  observed = Promise.resolve(); // everything the host was told so far
  // Tools of a candidate must not run before the host has activated its window.
  hooks = { PreToolUse: [{ timeout: 100, onFailure: "block", hooks: [() => this.#beforeTool()] }] };

  constructor(session, { window, candidate, systemPrompt, usage, active, programs, goesOn }) {
    this.#draws = programs;
    this.#goesOn = goesOn;
    this.#session = session;
    this.#window = window;
    this.#plan = candidate;
    this.#systemPrompt = systemPrompt;
    this.#usage = usage;
    this.#active = active;
    this.committed = !candidate;
    this.#ready = candidate ? new Promise((resolve) => (this.letToolsRun = resolve)) : Promise.resolve(true);
  }

  get candidate() {
    return Boolean(this.#plan);
  }

  captureFirstRequest(prompt, teamBytes) {
    if (!this.#plan) return;
    this.#firstRequest = firstRequestSize(prompt, teamBytes);
    if (this.#firstRequest && teamBytes) this.#firstRequest.team_bytes = teamBytes;
  }

  async #beforeTool() {
    if ((await this.#ready) && this.#active()) {
      await this.observed;
      return {};
    }
    return {
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        permissionDecision: "deny",
        permissionDecisionReason: "Candidate context has not been activated",
      },
    };
  }

  /** Asks the host after every batch of tool calls whether the turn should go on in a new window. */
  async afterBatch(input, userInputWaits) {
    if (!this.#active() || !this.#request || input.session_id !== this.#request.native) return {};
    await this.observed;
    const plan = await this.#ask("prepare").catch((error) => this.#stay(error.message));
    if (this.proposal) return { continue: false, stopReason: "Harness context handoff at a completed tool batch" };
    if (plan.budget_exhausted && this.#canLeave()) {
      this.budgetExhausted = true;
      return { continue: false, stopReason: "Harness delegation rollover budget exhausted" };
    }
    const refusal = plan.ledger_rejected || plan.switch_rejected || (plan.need_ledger && NEED_LEDGER);
    if (refusal) return batchContext(refusal);
    if (this.#draws && (await this.#drawPrograms(input, userInputWaits)))
      return { continue: false, stopReason: "Harness program pictures at a completed tool batch" };
    return {};
  }

  /** Whether the turn has to stop here so that programs of this batch become pictures. */
  async #drawPrograms(input, userInputWaits) {
    const mayStop = () => {
      const turn = this.#session.activeTurn;
      return this.#canLeave() && !turn.hotGate && !turn.hotVerdict;
    };
    const calls = (input.tool_calls ?? []).filter(
      (call) => call.tool_name === PROGRAM_TOOL && call.tool_use_id && typeof call.tool_input?.code === "string",
    );
    if (!calls.length || !mayStop()) return false;
    const native = this.#request.native;
    const programs = calls.map((call) => ({ id: call.tool_use_id, code: call.tool_input.code }));
    const reply = await this.#window.call("draw_programs", { native, programs }).catch(() => null);
    if (!reply?.programs?.length) return false;
    if ((await userInputWaits?.()) || !mayStop()) {
      await this.#window.call("drop_programs").catch(() => {});
      return false;
    }
    const session = this.#session;
    this.programs = {
      native,
      file:
        input.transcript_path || session.transcriptPath || session.transcriptResolver?.(native, session.cwd) || null,
      ids: input.tool_calls.map((call) => call.tool_use_id).filter(Boolean),
      programs: new Map(reply.programs.map(({ id, blocks }) => [id, blocks])),
      note: reply.note,
      rules: reply.rules,
    };
    session.activeTurn.windowTransition = true;
    return true;
  }

  /** What the host decides about the window. `proposal` is the next one when the turn has to go on there. */
  async #ask(op, more = {}) {
    const turn = this.#session.activeTurn;
    const native = this.#request?.native;
    const args = { ...more, native, messages: turn?.messages, message_waits: turn?.messageWaits };
    const plan = await this.#window.call(op, args);
    if (!plan.switch) return plan;
    if (!this.#canLeave()) {
      const goesOn = op === "prepare"; // after "complete" there is no model that could hear the answer
      return this.#stay("A message or a cancellation arrived before the boundary", goesOn);
    }
    this.proposal = { ...plan, old: native };
    turn.windowTransition = true;
    return plan;
  }

  /** Only this conversation has a message that the model has not read yet. */
  #canLeave() {
    return this.#active() && !this.#session.activeTurn.messageWaits;
  }

  /** The answer of the host has what a model must hear that has asked for the new window. */
  #stay(message, goesOn = true) {
    const message_waits = this.#session.activeTurn?.messageWaits;
    const continuing_old_window = goesOn && Boolean(this.#active());
    return this.#window.call("failed", { message, message_waits, continuing_old_window }).catch(() => ({}));
  }

  /** Returns whether the message belongs to the turn. */
  async frame(msg, confirmTeamOffer) {
    if (this.#goesOn) {
      // The new segment is running: a steer reaches it again.
      this.#goesOn = false;
      const turn = this.#session.activeTurn;
      if (turn) turn.windowTransition = false;
    }
    if (!this.committed && !(await this.#activate(msg, confirmTeamOffer))) return false;
    this.#tellHost(requestSample(msg));
    this.letToolsRun(true);
    return msg.type !== "result" || this.#onResult(msg);
  }

  #tellHost(sample) {
    if (!sample || this.#seen.has(sample.request)) return;
    this.#seen.add(sample.request);
    this.#request = sample;
    this.observed = this.observed.then(() => this.#window.call("observe", sample)).catch(() => {});
  }

  /** The first answer of the model in the new window makes it the window of the turn. */
  async #activate(msg, confirmTeamOffer) {
    const sample = requestSample(msg);
    if (sample) this.candidateUsage = msg.message?.usage ?? msg.event?.message?.usage;
    if (!sample || !this.#active()) {
      if (msg.type === "result")
        this.failed = new Error(msg.result || msg.errors?.join("; ") || "Candidate ended before a model response");
      return false;
    }
    if (sample.tokens >= this.#plan.limit_tokens) {
      throw new BridgeError(
        "HANDOFF_PREFIX_TOO_LARGE",
        `The first request in the candidate context already uses ${sample.tokens} / ${this.#plan.limit_tokens} input tokens. Shorten the continuation context before retrying.`,
      );
    }
    await this.#commit(sample.native);
    if (!this.committed) {
      this.letToolsRun(false);
      throw this.failed;
    }
    // Before any tool of the new window runs: its next batch may already offer the next updates.
    await confirmTeamOffer?.();
    const turn = this.#session.activeTurn;
    this.#session.systemPrompt = this.#systemPrompt;
    turn?.beginNativeWindow();
    if (turn) {
      turn.systemFingerprint = JSON.stringify(this.#systemPrompt);
      turn.windowTransition = false;
    }
    this.#session.emit("window_handoff", { session_id: sample.native, previous_session_id: this.#plan.old });
    return true;
  }

  async #commit(native) {
    for (let attempt = 0; attempt < COMMIT_ATTEMPTS && !this.committed; attempt++) {
      try {
        const reply = await this.#window.call("commit", {
          native,
          token: this.#plan.token,
          system_prompt: this.#systemPrompt ?? null,
          first_sdk_request: this.#firstRequest,
        });
        if (!reply.committed) throw new Error("Missing commit acknowledgment");
        this.committed = true;
        this.ambiguous = false;
      } catch (error) {
        this.failed = error;
        this.ambiguous = !(error instanceof WindowRejected);
        if (!this.ambiguous) return;
      }
    }
  }

  async #onResult(msg) {
    const at_batch = !msg.is_error && msg.stop_reason === "tool_use";
    if (this.proposal && at_batch) return this.#leaveWindow(msg);
    if (this.programs) {
      if (at_batch) return this.#leaveWindow(msg);
      this.programs = null;
      this.#session.activeTurn.windowTransition = false;
      await this.#window.call("drop_programs").catch(() => {});
    }
    if (this.proposal) {
      const message = "Claude did not stop successfully at the tool boundary";
      await this.#window.call("failed", { message, continuing_old_window: false }).catch(() => {});
      this.proposal = null;
    }
    await this.observed;
    const normal =
      msg.is_error === false &&
      (["end_turn", "stop", "stop_sequence"].includes(msg.stop_reason) ||
        (msg.stop_reason == null && msg.subtype === "success"));
    const turn = this.#session.activeTurn;
    if (turn) turn.ending = true;
    // The model may have asked for a window without an answer. Then it ended its turn because it expects the next one.
    // The host also tells the sender of a message that came too late for the model.
    await this.#ask("complete", { normal, at_batch, unread: turn?.unreadMessages }).catch(() => {});
    if (this.proposal) {
      turn.ending = false;
      return this.#leaveWindow(msg);
    }
    if (this.#usage.split) {
      // The result has the sum of all windows. The host also gets the last one, to tell a report from a lower bound.
      msg.harness_window_result_usage = msg.usage ?? null;
      if (this.#usage.before && msg.usage) msg.usage = addUsage(this.#usage.before, msg.usage);
    }
    return true;
  }

  /** This result ends the window, not the turn. */
  #leaveWindow(msg) {
    addToSplit(this.#usage, msg.usage);
    this.#session.emit("window_usage", { usage: msg.usage ?? null });
    return false;
  }
}

function addToSplit(usage, more) {
  usage.split = true;
  usage.before = addUsage(usage.before, more);
}

/**
 * The host takes every "429" in this message for a rate limit, and a random id can contain it. Ids stay in the details.
 */
function declinedSwitch(code, message, plan) {
  const reason = declineReason(plan);
  const shown = reason?.replace(/-?[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/gi, "") ?? "not reported by the Harness";
  return new BridgeError(code, `${message} Reason: ${shown}.`, { reason });
}

/** Of the prompt that opens a window. The steers that follow it are not part of the first request. */
function firstRequestSize(prompt, teamBytes) {
  try {
    if (typeof prompt === "string") return { text_utf8_bytes: Buffer.byteLength(prompt), image_count: 0 };
    if (!Array.isArray(prompt)) return undefined;
    let bytes = 0;
    let images = 0;
    let referenceBytes = 0;
    for (const [i, block] of prompt.entries()) {
      if (block?.type === "text" && typeof block.text === "string") {
        const size = Buffer.byteLength(block.text);
        bytes += size;
        // Where the images came from stands between the first text and the updates of the team at the end.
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
