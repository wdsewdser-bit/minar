#!/usr/bin/env node
// Runs the scripts of a session, one at a time, each in a worker thread. This thread stays free while a script loops.
// The host sends one JSON object per line and gets its answers the same way.
import readline from "node:readline";
import { setFlagsFromString } from "node:v8";
import { Worker } from "node:worker_threads";

/** What is left to a script to end by itself when its time is up. */
const GRACE_MS = 50;
const WORKER_URL = new URL("./sandbox_worker.mjs", import.meta.url);

// The permission checks stand behind h.*, so no script may get to Node itself. A script can lay hands on an object of
// the worker, an error of import() for one, but its constructors then compile nothing. The sandbox has a switch of its own.
setFlagsFromString("--disallow-code-generation-from-strings");

let worker = null;
let workerGen = 0;
let ready = false;
let activeCall = null;

// JSON.stringify writes half an emoji as a \udXXX escape. serde_json rejects that, and the
// whole line (logs, return value, h.* arguments) would be lost with it.
const LONE_SURROGATE = /(?<!\\)((?:\\\\)*)\\ud[89a-f][0-9a-f]{2}/g;

function writeMsg(obj) {
  const json = JSON.stringify(obj);
  process.stdout.write((json.includes("\\ud") ? json.replace(LONE_SURROGATE, "$1\uFFFD") : json) + "\n");
}

// The host is gone.
process.stdout.on("error", () => process.exit(0));

function spawnWorker() {
  const spawned = new Worker(WORKER_URL, { workerData: { workerGen: ++workerGen } });
  let reason;
  // One that was replaced may still send, and its end is no news.
  spawned.on("message", (msg) => {
    if (spawned === worker) onWorkerMessage(msg);
  });
  spawned.on("error", (err) => {
    reason = err?.message || String(err);
  });
  spawned.on("exit", (code) => {
    if (spawned === worker) onWorkerExit(reason ?? `it exited with code ${code}`);
  });
  worker = spawned;
}

function onWorkerExit(reason) {
  if (!ready) {
    // Another worker would fail as well. The host reports what stands on stderr.
    process.stderr.write(`sandbox worker did not start: ${reason}\n`, () => process.exit(1));
    return;
  }
  worker = null;
  if (activeCall) cutShort("WORKER_ERROR", `the sandbox worker ended: ${reason}`);
}

/** Takes the running call off: whatever still comes for it is dropped. */
function endCall() {
  const call = activeCall;
  activeCall = null;
  clearTimeout(call.timer);
  return { ...call, durationMs: Number((process.hrtime.bigint() - call.startNs) / 1_000_000n) };
}

/** A script that was cut short may loop for ever: the next one gets a new worker. */
function dropWorker() {
  void worker?.terminate();
  worker = null;
}

/** Ends the running call in place of its script. */
function cutShort(code, message) {
  const { callId, durationMs, logs, logsTruncated, dropped } = endCall();
  const [droppedLogCalls, droppedErrorCalls] = dropped;
  dropWorker();
  writeMsg({
    type: "exec_result",
    call_id: callId,
    ok: false,
    error: { code, message },
    logs,
    duration_ms: durationMs,
    ...(droppedLogCalls > 0 || logsTruncated
      ? { logs_truncated: true, dropped_log_calls: droppedLogCalls, dropped_error_calls: droppedErrorCalls }
      : {}),
  });
}

function onWorkerMessage(msg) {
  if (msg.type === "ready") {
    // The host gives the start its own time, longer than that of a program: nothing of it may be left for the first call.
    if (!ready) writeMsg({ type: "ready", pid: process.pid, node_version: process.version });
    ready = true;
    return;
  }
  if (!activeCall) return;
  if (msg.type === "log_line") {
    activeCall.logs.push(msg.line);
    activeCall.logsTruncated ||= msg.truncated;
    if (activeCall.liveLogs) {
      writeMsg({ type: "exec_log", call_id: activeCall.callId, text: msg.line.slice(0, 2048) });
    }
  } else if (msg.type === "rpc_call") {
    writeMsg(msg);
  } else {
    const { abandoned, ...result } = msg;
    const { durationMs } = endCall();
    if (abandoned) dropWorker();
    writeMsg({ ...result, duration_ms: durationMs });
  }
}

function onExec({ call_id: callId, code, timeout_ms: timeoutMs, live_logs: liveLogs }) {
  if (!worker) spawnWorker();
  activeCall = {
    callId,
    liveLogs,
    startNs: process.hrtime.bigint(),
    logs: [],
    logsTruncated: false,
    // The worker counts here what its call drops of the logs: a script that loops for ever keeps it from sending.
    dropped: new Int32Array(new SharedArrayBuffer(8)),
    // The worker ends the script when its time is up, except for one that loops after an await.
    timer: setTimeout(cutShort, timeoutMs + GRACE_MS, "TIMEOUT", `run_code exceeded timeout of ${timeoutMs}ms`),
  };
  worker.postMessage({ type: "exec", call_id: callId, code, timeout_ms: timeoutMs, dropped: activeCall.dropped });
}

function onCancel({ call_id: callId, code, reason }) {
  if (callId === activeCall?.callId) cutShort(code, reason);
}

const HANDLERS = {
  exec: onExec,
  rpc_result: (msg) => worker?.postMessage(msg),
  cancel: onCancel,
  shutdown: () => process.exit(0),
};

spawnWorker();

const lines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
lines.on("line", (line) => {
  const msg = JSON.parse(line);
  HANDLERS[msg.type](msg);
});
lines.on("close", () => process.exit(0));
