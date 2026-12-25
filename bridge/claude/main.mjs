// The bridge process between the Harness server and Claude: requests come in over stdin, answers and events leave over
// stdout, one JSON value per line. docs/development/claude-bridge-protocol.md describes them.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { isMain } from "../is-main.mjs";
import { BridgeError } from "./errors.mjs";
import { lineReader } from "./lines.mjs";
import { OPERATIONS, PROTOCOL_VERSION } from "./operations.mjs";
import { ClaudeBridgeSession } from "./session.mjs";
import { FrameWriter } from "./stdio.mjs";
import { sweepTokenFiles, transcriptBackupDir } from "./temp-files.mjs";

export function createBridgeServer({
  stdin = process.stdin,
  stdout = process.stdout,
  stderr = process.stderr,
  sessionOptions = {},
  onShutdown = null,
  onOutputClosed = null,
  flushTimeoutMs = 5000,
} = {}) {
  const output = new FrameWriter(stdout, { stderr, flushTimeoutMs, onClosed: onOutputClosed });
  const session = new ClaudeBridgeSession({
    ...sessionOptions,
    emitEvent: (ev) => {
      void output.write(ev);
    },
  });

  const refuse = (id, error) => {
    const code = error?.code || "INTERNAL_ERROR";
    const message = error?.message || String(error);
    void output.write({ type: "response", id, ok: false, error: { code, message, details: error?.details || {} } });
  };

  // Requests do not wait for each other: a turn can be stopped while it is starting.
  const running = new Set();
  const start = (request) => {
    const work = dispatch(request).finally(() => running.delete(work));
    running.add(work);
  };
  const waitForInFlight = async () => {
    while (running.size > 0) await Promise.all(running);
  };

  async function dispatch(request) {
    const id = request?.id ?? null;
    const reason = whyRefused(request);
    if (reason) return refuse(id, reason);

    const respond = (result) => void output.write({ type: "response", id, ok: true, result });
    let exitCode = 0;
    try {
      const result = await OPERATIONS[request.op](session, request.params || {}, respond);
      if (result !== undefined) respond(result);
    } catch (error) {
      exitCode = 1;
      refuse(id, error);
    }
    if (request.op !== "shutdown") return;
    await output.flush().catch(() => {
      exitCode = 1;
    });
    cleanup();
    onShutdown?.(exitCode);
  }

  const input = lineReader((line) => {
    let request;
    try {
      request = JSON.parse(line);
    } catch (error) {
      refuse(null, new BridgeError("INVALID_JSON", `Malformed JSON request: ${error.message}`));
      return;
    }
    start(request);
  });
  const listeners = {
    data: (chunk) => input.push(chunk),
    end: () => input.end(),
    error: (error) => {
      session.hot.end("stdin_error");
      if (!stderr.writableEnded && !stderr.destroyed) {
        stderr.write(`[claude-bridge] stdin error: ${error?.message || error}\n`);
      }
    },
  };
  stdin.setEncoding?.("utf8");
  for (const [event, listener] of Object.entries(listeners)) stdin.on(event, listener);
  const cleanup = () => {
    for (const [event, listener] of Object.entries(listeners)) stdin.off(event, listener);
  };

  return {
    session,
    cleanup,
    waitForInFlight,
    writeLine: (frame) => output.write(frame),
    flushStdout: () => output.flush(),
  };
}

function whyRefused(request) {
  const op = request?.op;
  if (!op || typeof op !== "string") return new BridgeError("INVALID_REQUEST", 'Missing string "op" field');
  if (request.protocol_version !== undefined && request.protocol_version !== PROTOCOL_VERSION)
    return new BridgeError("PROTOCOL_MISMATCH", "Expected bridge protocol " + PROTOCOL_VERSION);
  if (!Object.hasOwn(OPERATIONS, op)) return new BridgeError("UNKNOWN_OP", `Unknown op: ${op}`);
  return null;
}

/** The end of the process when its host is gone. */
export async function finishBridgeOnEof(server, { exit = (code) => process.exit(code), stderr = process.stderr } = {}) {
  let exitCode = 0;
  try {
    // The end of stdin is final: a server that only hands over to the next one leaves the keeper connected. Release a
    // held turn first, because the requests below may wait for it.
    server.session.hot.end("stdin_eof");
    await server.flushStdout();
    await server.waitForInFlight();
    await server.session.stop("stdin_eof");
    await server.flushStdout();
  } catch (error) {
    exitCode = 1;
    if (error.code !== "STDOUT_FLUSH_TIMEOUT") stderr.write(`[claude-bridge] shutdown failed: ${error.message}\n`);
  }
  server.cleanup();
  exit(exitCode);
}

/** Read beside this script: the working directory is another project, and the keeper can be older than this release. */
function releaseCommit() {
  try {
    const { commit } = JSON.parse(readFileSync(new URL("../../deploy-release.json", import.meta.url), "utf8"));
    return typeof commit === "string" ? commit : null;
  } catch {
    return null; // a checkout, not a release
  }
}

if (isMain(import.meta.url)) {
  const commit = releaseCommit();
  if (commit) {
    const script = fileURLToPath(import.meta.url);
    process.stderr.write(`[claude-bridge] started pid=${process.pid} release=${commit} script=${script}\n`);
  }

  let ending = false;
  const endOnce = (end) => {
    if (ending) return;
    ending = true;
    end();
  };
  const hostGone = () => endOnce(() => void finishBridgeOnEof(server));
  const server = createBridgeServer({
    sessionOptions: { backupDir: transcriptBackupDir() },
    onShutdown: (exitCode) => endOnce(() => process.exit(exitCode)),
    onOutputClosed: hostGone,
  });
  process.stdin.on("end", hostGone);

  // Only the Harness server sets this variable, so tests and manual runs never delete anything.
  if (process.env.HARNESS_CLAUDE_CHANNEL) {
    void sweepTokenFiles().then(({ length }) => {
      if (length) process.stderr.write(`[claude-bridge] removed ${length} stale token file(s)\n`);
    });
  }
}
