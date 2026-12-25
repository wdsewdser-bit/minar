// Real Node.js processes and message streams in tests.
import { spawn } from "node:child_process";
import { EventEmitter, once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

/** Only a real hang takes this long, however busy the machine is. */
export const HANG_MS = 60_000;

/** Collects the JSON lines of a stream. `waitFor` also finds a message that arrived before the call. */
export function readMessages(stream) {
  const lines = [];
  const messages = [];
  const arrived = new EventEmitter();
  let ended = false;
  let rest = "";
  stream.setEncoding("utf8");
  stream.on("data", (text) => {
    const parts = (rest + text).split("\n");
    rest = parts.pop();
    for (const line of parts.filter((part) => part.trim())) {
      lines.push(line);
      messages.push(JSON.parse(line));
    }
    arrived.emit("change");
  });
  stream.on("close", () => {
    ended = true;
    arrived.emit("change");
  });
  const waitFor = async (matches) => {
    const signal = AbortSignal.timeout(HANG_MS);
    for (;;) {
      const message = messages.find(matches);
      if (message) return message;
      if (ended) throw new Error("The stream ended without the expected message:\n" + lines.join("\n"));
      await once(arrived, "change", { signal });
    }
  };
  return { lines, messages, waitFor };
}

/**
 * Starts a Node.js program in an empty directory of its own and stops it when the test ends, also when the test fails:
 * a child that is still running keeps the test file, and with it `node --test`, from ever ending.
 */
export function startNode(t, args, env = process.env) {
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), "minar-child-"));
  const child = spawn(process.execPath, args, { cwd, env, windowsHide: true });
  const exited = once(child, "close").then(([code]) => code);
  t.after(async () => {
    child.kill("SIGKILL");
    if (child.exitCode === null && child.signalCode === null) await once(child, "exit");
    for (const pipe of child.stdio) pipe.destroy(); // A process that the child started may hold the other end.
    fs.rmSync(cwd, { recursive: true, force: true, maxRetries: 5 });
  });
  child.stdin.on("error", () => {}); // The child may end while something is written to it.
  let stderr = "";
  child.stderr.setEncoding("utf8").on("data", (text) => {
    stderr += text;
  });
  const send = (message) => child.stdin.write(JSON.stringify(message) + "\n");
  return { child, cwd, exited, send, stderr: () => stderr, ...readMessages(child.stdout) };
}
