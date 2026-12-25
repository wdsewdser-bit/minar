import { setTimeout as delay } from "node:timers/promises";
import { ptyError } from "./interactive-env.mjs";

const MAX_CONTROL_CHARS = 16384;

/** The process of pty-host.py, which runs the Claude CLI in a Windows terminal that nobody sees. */
export class PtyHost {
  /** The host has started the CLI. */
  started = false;
  #child;
  #stop;
  #exited;
  #live = true;
  #failure = null;
  #partialLine = "";

  /** `stop` is the signal that ends the turn: what breaks after it is no failure. */
  constructor(child, stop) {
    this.#child = child;
    this.#stop = stop;
    this.#exited = new Promise((resolve) => {
      child.once("close", () => {
        this.#live = false;
        resolve(true);
      });
    });
    child.once("error", () => {
      this.#failure = ptyError("PTY_SPAWN_FAILED", "Unable to start the interactive Claude PTY");
    });
    child.stderr?.resume();
    child.stdin.on("error", () => {
      if (!stop.aborted) this.#failure = ptyError("PTY_INPUT_FAILED", "ConPTY input disconnected");
    });
    child.stdout.on("data", (chunk) => this.#read(chunk.toString()));
    stop.addEventListener("abort", () => this.#requestEnd(), { once: true });
  }

  #read(text) {
    this.#partialLine += text;
    if (this.#partialLine.length > MAX_CONTROL_CHARS) {
      this.#failure = ptyError("PTY_PROTOCOL_ERROR", "PTY control message is too large");
      return;
    }
    const lines = this.#partialLine.split("\n");
    this.#partialLine = lines.pop();
    for (const line of lines.filter(Boolean)) {
      try {
        this.#handle(JSON.parse(line));
      } catch {
        this.#failure = ptyError("PTY_PROTOCOL_ERROR", "Unrecognized PTY control frame");
      }
    }
  }

  #handle({ event }) {
    if (event === "started") this.started = true;
    if (event === "not_started")
      this.#failure = ptyError("PTY_SPAWN_FAILED", "The PTY host could not start the official Claude executable");
    if (event === "exit" && !this.#stop.aborted)
      this.#failure = ptyError("PTY_CLI_EXIT", "Claude CLI exited before a verified end of turn");
  }

  /** Throws if the CLI cannot go on. */
  check() {
    if (this.#failure) throw this.#failure;
    if (!this.#live) throw ptyError("PTY_CLI_EXIT", "Claude CLI exited before a verified end of turn");
  }

  paste(text) {
    this.#child.stdin.write(JSON.stringify({ type: "input", text, paste: true }) + "\n");
  }

  #requestEnd() {
    const { stdin } = this.#child;
    if (!stdin.destroyed && !stdin.writableEnded) stdin.end(JSON.stringify({ type: "kill" }) + "\n");
  }

  /** Resolves when the host and all it has started are gone. */
  async end(waitMs) {
    this.#requestEnd();
    if (await this.#exitsWithin(waitMs)) return;
    this.#child.kill(); // Closing the host's Windows job also kills the descendants.
    if (!(await this.#exitsWithin(waitMs)))
      throw ptyError("PTY_EXIT_UNCONFIRMED", "Could not confirm termination of the Claude PTY host");
  }

  #exitsWithin(ms) {
    return Promise.race([this.#exited, delay(ms, false, { ref: false })]);
  }
}
