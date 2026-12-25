import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { INTERACTIVE_LOGIN, INTERACTIVE_TRUST, ptyError } from "./interactive-env.mjs";
import { TurnTranscript } from "./interactive-transcript.mjs";
import { LogTail } from "./log-tail.mjs";

const MAX_SCREEN_CHARS = 48000;

/** What the CLI asks on its screen instead of taking a prompt. Not for a screen that shows the text of the user. */
function terminalIssue(text) {
  const screen = text
    .replace(/\x1b\][^\x07]*(?:\x07|\x1b\\)/g, " ")
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, " ")
    .replace(/\s+/g, " ");
  if (/trust this (?:folder|workspace)|is this a project you created|quick safety check/i.test(screen))
    return ptyError(
      "PTY_WORKSPACE_UNTRUSTED",
      "Claude CLI has not trusted this workspace. Open PowerShell in that directory, run " +
        INTERACTIVE_TRUST +
        ", and review and accept the trust dialog yourself.",
    );
  if (
    /select login method|should i use this api key|not logged in|choose (?:the |a )?theme|choose the text style/i.test(
      screen,
    )
  )
    return ptyError(
      "PTY_LOGIN_REQUIRED",
      "Complete onboarding and login in the isolated profile from PowerShell: " + INTERACTIVE_LOGIN,
    );
  if (/no conversation found|invalid session id|cannot resume/i.test(screen))
    return ptyError(
      "PTY_RESUME_NOT_FOUND",
      "This conversation is not available in the selected Claude profile. Switch back or start a new Harness session.",
    );
  return null;
}

/**
 * One turn of the interactive CLI. It has no output to read, so the turn is followed through the files that it and its
 * hooks write: the screen until the prompt is in, then the events of the hooks and the transcript.
 */
export class InteractiveTurn {
  /** The usage of the account from the status line. */
  quota;
  #host;
  #text;
  #plan;
  #limits;
  #screen;
  #screenTail = "";
  #events;
  #startedAt = Date.now();
  /** The event of the CLI's start, and when it came. */
  #ready;
  #readyAt;
  #submittedAt;
  /** The CLI's own name of the prompt, once it has confirmed it. */
  #promptId;
  #lastEventAt = 0;
  #stopped;
  /** The event that the CLI asks something on its screen, which nobody sees. */
  #question;
  #transcript;

  constructor(host, text, plan, files, limits) {
    this.#host = host;
    this.#text = text;
    this.#plan = plan;
    this.#limits = limits;
    this.#screen = new LogTail(files.screen);
    this.#events = new LogTail(files.events);
  }

  /** The messages of the turn, in the form of the SDK. Returns whether it came to its end before `stop`. */
  async *messages(stop) {
    while (!stop.aborted) {
      this.#host.check();
      this.#readScreen();
      for (const event of this.#events.rows()) this.#handle(event);
      if (!this.#submittedAt && this.#isReady()) this.#submit();
      if (this.#promptId) {
        for (const message of this.#transcript.newMessages()) {
          yield message;
          if (stop.aborted) return false;
        }
      }
      if (this.#stopped && this.#transcript.isComplete(this.#stopped.textHash)) {
        yield this.#transcript.result();
        return true;
      }
      if (this.#question) {
        if (!this.#question.refused)
          throw ptyError("PTY_QUESTION", "Claude CLI asks something in its terminal, where nobody can answer");
        yield this.#transcript.refusal();
        return true;
      }
      this.#checkLimits(Date.now());
      await delay(this.#limits.pollMs, undefined, { signal: stop }).catch((error) => {
        if (!stop.aborted) throw error;
      });
    }
    return false;
  }

  #readScreen() {
    const text = this.#screen.text();
    if (this.#submittedAt) return; // From here on the screen repeats the prompt.
    this.#screenTail = (this.#screenTail + text).slice(-MAX_SCREEN_CHARS);
    const issue = terminalIssue(this.#screenTail);
    if (issue?.code === "PTY_WORKSPACE_UNTRUSTED") issue.message += " Directory: " + this.#plan.cwd;
    if (issue) throw issue;
  }

  #handle(row) {
    if (row?.session_id !== this.#plan.sid) return;
    if (row.event === "start" && !this.#ready) {
      this.#ready = row;
      this.#readyAt = Date.now();
    }
    if (!this.#submittedAt) return;
    this.#lastEventAt = Date.now();
    if (row.event === "prompt") {
      if (row.matches !== true || this.#promptId || typeof row.prompt_id !== "string" || !row.prompt_id)
        throw ptyError("PTY_PROMPT_MISMATCH", "Claude CLI did not receive the expected prompt exactly once");
      this.#promptId = row.prompt_id;
    }
    if (!this.#promptId || row.prompt_id !== this.#promptId) return;
    if (row.event === "failure")
      throw ptyError(
        /rate_limit/.test(row.kind) ? "PTY_RATE_LIMIT" : "PTY_API_FAILED",
        "Claude CLI StopFailure: " + row.kind,
      );
    if (row.event === "stop") this.#stopped ??= { at: Date.now(), textHash: row.text_hash };
    if (row.event === "notice" && row.asks) this.#question ??= row;
    if (row.event === "status" && Object.keys(row.usage?.rate_limits ?? {}).length) this.quota = row.usage;
  }

  #isReady() {
    return this.#ready && this.#host.started && Date.now() - this.#readyAt >= this.#limits.readyMs;
  }

  #submit() {
    const { projects, sid, resumeFile } = this.#plan;
    const { transcript_path, model } = this.#ready;
    this.#transcript = new TurnTranscript(projects, transcript_path, sid, model);
    if (resumeFile && path.relative(resumeFile, transcript_path))
      throw ptyError("PTY_RESUME_NOT_FOUND", "The CLI did not open the requested transcript");
    this.#submittedAt = Date.now();
    this.#host.paste(this.#text);
  }

  #checkLimits(now) {
    const { bootMs, promptMs, settleMs, turnMs } = this.#limits;
    if (!this.#submittedAt) {
      if (now - this.#startedAt < bootMs) return;
      throw ptyError(
        "PTY_START_TIMEOUT",
        "Claude CLI did not reach a trusted, authenticated prompt before the startup watchdog",
      );
    }
    if (!this.#promptId && now - this.#submittedAt >= promptMs)
      throw ptyError("PTY_PROMPT_TIMEOUT", "Claude CLI did not confirm the submitted prompt");
    if (this.#stopped) {
      if (now - this.#stopped.at < settleMs) return;
      throw ptyError("PTY_TRANSCRIPT_INCOMPLETE", "Claude CLI stopped without a complete assistant transcript");
    }
    // A running tool writes nothing, so its time is not silence.
    if (this.#transcript.toolRuns) return;
    if (now - Math.max(this.#submittedAt, this.#lastEventAt, this.#transcript.activeAt) >= turnMs)
      throw ptyError("PTY_TURN_TIMEOUT", "Claude CLI did not report a completed turn before the watchdog");
  }
}
