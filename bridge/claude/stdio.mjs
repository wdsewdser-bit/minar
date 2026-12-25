// The output of the bridge: one JSON value per line on stdout.

import { BridgeError } from "./errors.mjs";

export class FrameWriter {
  #stdout;
  #stderr;
  #flushTimeoutMs;
  #unwritten = new Set();

  /** Without a listener for "error", a host that closes stdout would end the process at once, and leave Claude running. */
  constructor(stdout, { stderr, flushTimeoutMs, onClosed }) {
    this.#stdout = stdout;
    this.#stderr = stderr;
    this.#flushTimeoutMs = flushTimeoutMs;
    stdout.on("error", () => onClosed?.());
  }

  /** The frames leave in the order of the calls. The result is there when this one has left the process. */
  write(frame) {
    if (this.#stdout.writableEnded || this.#stdout.destroyed) return Promise.resolve();
    const line = JSON.stringify(frame) + "\n";
    // The callback also runs when the stream fails; nobody is left to read the frame then.
    const written = new Promise((resolve) => this.#stdout.write(line, () => resolve()));
    this.#unwritten.add(written);
    written.finally(() => this.#unwritten.delete(written));
    return written;
  }

  /** Waits until every frame has left the process: what is still in it when it ends is lost. */
  async flush() {
    let late = false;
    const deadline = Promise.withResolvers();
    const timer = setTimeout(() => {
      late = true;
      deadline.resolve();
    }, this.#flushTimeoutMs);
    while (this.#unwritten.size > 0 && !late) await Promise.race([Promise.all(this.#unwritten), deadline.promise]);
    clearTimeout(timer);
    if (this.#unwritten.size === 0) return;
    const error = new BridgeError("STDOUT_FLUSH_TIMEOUT", "stdout flush timed out; output may be truncated");
    this.#stderr.write(`[claude-bridge] ${error.code}: ${error.message}\n`);
    throw error;
  }
}
