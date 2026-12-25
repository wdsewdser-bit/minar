import fs from "node:fs";
import { StringDecoder } from "node:string_decoder";
import { ptyError } from "./interactive-env.mjs";

const MAX_LOG_BYTES = 64 * 1024 * 1024;

/** Reads what is new in a file that the interactive CLI appends to. */
export class LogTail {
  #file;
  #base;
  #offset;
  #decoder = new StringDecoder("utf8");
  #partialLine = "";

  /** Starts after the first `base` bytes. The file may not exist yet. */
  constructor(file, base = 0) {
    this.#file = file;
    this.#base = base;
    this.#offset = base;
  }

  text() {
    const size = fs.statSync(this.#file, { throwIfNoEntry: false })?.size ?? 0;
    if (size < this.#offset || size - this.#base > MAX_LOG_BYTES)
      throw ptyError("PTY_LOG_LIMIT", "An interactive CLI log was reset or exceeded the turn byte limit");
    if (size === this.#offset) return "";
    const fd = fs.openSync(this.#file, "r");
    try {
      const buffer = Buffer.allocUnsafe(size - this.#offset);
      const read = fs.readSync(fd, buffer, 0, buffer.length, this.#offset);
      this.#offset += read;
      return this.#decoder.write(buffer.subarray(0, read));
    } finally {
      fs.closeSync(fd);
    }
  }

  /** The values of the new lines of JSON. A line without its end waits for the rest. */
  rows() {
    const lines = (this.#partialLine + this.text()).split("\n");
    this.#partialLine = lines.pop();
    return lines
      .filter((line) => line.trim())
      .map((line) => {
        try {
          return JSON.parse(line);
        } catch {
          throw ptyError("PTY_LOG_INVALID", "Interactive CLI produced invalid JSONL");
        }
      });
  }

  get endsWithinLine() {
    return this.#partialLine !== "";
  }
}
