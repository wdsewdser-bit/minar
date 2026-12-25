#!/usr/bin/env node
import readline from "node:readline";
import { Worker } from "node:worker_threads";

const DEFAULT_TIMEOUT_MS = 30_000;
const WATCHDOG_GRACE_MS = 50;
const CANCEL_GRACE_MS = 50;
const WORKER_URL = new URL("./sandbox_worker.mjs", import.meta.url);

let warmWorker = null;
let workerGen = 0;
let activeCall = null;
let ready = false;
let shuttingDown = false;

// JSON.stringify writes half an emoji as a \udXXX escape. serde_json rejects that, and the
// whole line (logs, return value, h.* arguments) would be lost with it.
const LONE_SURROGATE = /(?<!\\)((?:\\\\)*)\\ud[89a-f][0-9a-f]{2}/g;

function encodeLine(obj) {
  const json = JSON.stringify(obj);
  return json.includes("\\ud") ? json.replace(LONE_SURROGATE, "$1\uFFFD") : json;
}

function writeMsg(obj) {
  if (process.stdout.destroyed || process.stdout.writableEnded) return;
  try {
    process.stdout.write(encodeLine(obj) + "\n");
  } catch (err) {
    if (err?.code !== "EPIPE" && err?.code !== "ERR_STREAM_DESTROYED") {
      throw err;
    }
  }
}

process.stdout.on("error", (err) => {
  if (err?.code === "EPIPE" || err?.code === "ERR_STREAM_DESTROYED") {
    shutdownRunner(0);
  }
});

/** Whatever still comes for this call is dropped. */
function settle(call) {
  call.settled = true;
  clearTimeout(call.watchdogTimer);
  clearTimeout(call.cancelTimer);
}

/** How long the call has run, in whole milliseconds. */
function durationOf(call) {
  return Number((process.hrtime.bigint() - call.startNs) / 1_000_000n);
}

/** Answers a call that its script did not finish. Without `call` the script never started. */
function writeFailure(callId, code, message, call) {
  writeMsg({
    type: "exec_result",
    call_id: callId,
    ok: false,
    error: { code, message },
    logs: call?.fallbackLogs ?? [],
    duration_ms: call ? durationOf(call) : 0,
    revoked_late_timers: 0,
    ...(call?.fallbackLogsTruncated ? { logs_truncated: true, dropped_log_calls: 0, dropped_error_calls: 0 } : {}),
  });
}

function spawnWorker() {
  const gen = ++workerGen;
  const worker = new Worker(WORKER_URL, { workerData: { workerGen: gen } });
  worker.on("message", (msg) => onWorkerMessage(worker, msg));
  worker.on("error", (err) => onWorkerFatal(worker, err?.message || String(err)));
  worker.on("exit", (code) => {
    if (warmWorker === worker) {
      warmWorker = null;
    }
    if (activeCall && activeCall.worker === worker && !activeCall.settled) {
      onWorkerFatal(worker, `sandbox worker exited unexpectedly with code ${code}`);
    } else if (!shuttingDown && !warmWorker) {
      spawnWorker();
    }
  });
  warmWorker = worker;
  return worker;
}

// The host gives the start its own time, longer than that of a program: nothing of it may be left for the first call.
function announceReady() {
  if (ready) return;
  ready = true;
  writeMsg({ type: "ready", pid: process.pid, node_version: process.version });
}

function onWorkerFatal(worker, message) {
  if (!ready) {
    // Another worker would fail as well. The host reports what stands on stderr.
    shuttingDown = true;
    process.stderr.write(`sandbox worker did not start: ${message}\n`, () => process.exit(1));
    return;
  }
  if (warmWorker === worker) {
    warmWorker = null;
  }
  if (activeCall && activeCall.worker === worker && !activeCall.settled) {
    const call = activeCall;
    settle(call);
    activeCall = null;
    if (!shuttingDown) {
      spawnWorker();
    }
    writeFailure(call.callId, "WORKER_ERROR", message || "sandbox worker crashed", call);
  } else if (!shuttingDown && !warmWorker) {
    spawnWorker();
  }
}

// A script cut short by a timeout or cancel may still be looping; the next call needs a clean worker.
function discardWorker(worker) {
  if (warmWorker === worker) {
    warmWorker = null;
  }
  if (!shuttingDown) {
    spawnWorker();
  }
  return worker.terminate().catch(() => {});
}

async function forceTerminateCall(call, code, message) {
  if (call.settled) return;
  settle(call);
  await discardWorker(call.worker);
  if (activeCall === call) {
    activeCall = null;
  }
  writeFailure(call.callId, code, message, call);
}

function onWorkerMessage(worker, msg) {
  if (!msg || typeof msg !== "object") return;
  if (msg.type === "ready") {
    announceReady();
    return;
  }
  if (!activeCall || activeCall.worker !== worker || activeCall.settled) return;
  if (msg.call_id !== activeCall.callId) return;

  if (msg.type === "log_line") {
    activeCall.fallbackLogs.push(msg.line);
    if (msg.truncated) activeCall.fallbackLogsTruncated = true;
    if (activeCall.liveLogs) {
      writeMsg({
        type: "exec_log",
        call_id: activeCall.callId,
        text: msg.line.slice(0, 2048),
      });
    }
    return;
  }

  if (msg.type === "rpc_call") {
    if (activeCall.cancelling) return;
    writeMsg(msg);
    return;
  }

  if (msg.type === "exec_result") {
    const { abandoned, ...result } = msg;
    const call = activeCall;
    settle(call);
    activeCall = null;
    if (abandoned) void discardWorker(worker);
    writeMsg({
      ...result,
      duration_ms: durationOf(call),
    });
  }
}

function handleExec(msg) {
  const callId = String(msg.call_id ?? "");
  const code = typeof msg.code === "string" ? msg.code : "";
  const timeoutMs =
    typeof msg.timeout_ms === "number" && Number.isFinite(msg.timeout_ms) && msg.timeout_ms > 0
      ? Math.floor(msg.timeout_ms)
      : DEFAULT_TIMEOUT_MS;

  if (!callId) {
    writeFailure(callId, "INVALID_ARGUMENT", "missing call_id");
    return;
  }

  if (activeCall) {
    writeFailure(callId, "BUSY", `another call '${activeCall.callId}' is already active`);
    return;
  }

  const worker = warmWorker || spawnWorker();
  const call = {
    callId,
    worker,
    liveLogs: msg.live_logs === true,
    startNs: process.hrtime.bigint(),
    timeoutMs,
    settled: false,
    cancelling: false,
    fallbackLogs: [],
    fallbackLogsTruncated: false,
    watchdogTimer: null,
    cancelTimer: null,
  };
  activeCall = call;

  // Main-thread watchdog catches CPU-bound loops after `await` where the worker's
  // own event loop and vm.Script sync timeout cannot interrupt execution.
  call.watchdogTimer = setTimeout(() => {
    void forceTerminateCall(call, "TIMEOUT", `run_code exceeded timeout of ${timeoutMs}ms`);
  }, timeoutMs + WATCHDOG_GRACE_MS);

  worker.postMessage({
    type: "exec",
    call_id: callId,
    code,
    timeout_ms: timeoutMs,
  });
}

function handleRpcResult(msg) {
  if (!activeCall || activeCall.settled || activeCall.cancelling) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  activeCall.worker.postMessage(msg);
}

function handleCancel(msg) {
  if (!activeCall || activeCall.settled) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const call = activeCall;
  const code = typeof msg.code === "string" && msg.code ? msg.code : "CANCELLED";
  const reason = typeof msg.reason === "string" ? msg.reason : "cancelled by host";
  call.cancelling = true;
  call.worker.postMessage({
    type: "cancel",
    call_id: call.callId,
    code,
    reason,
  });
  if (!call.cancelTimer) {
    call.cancelTimer = setTimeout(() => {
      void forceTerminateCall(call, code, reason);
    }, CANCEL_GRACE_MS);
  }
}

function shutdownRunner(exitCode = 0, reason = "runner shutting down") {
  if (shuttingDown) return;
  shuttingDown = true;
  if (activeCall && !activeCall.settled) {
    const call = activeCall;
    settle(call);
    activeCall = null;
    writeFailure(call.callId, "CANCELLED", reason, call);
  }
  const worker = warmWorker;
  warmWorker = null;
  if (worker) {
    void worker.terminate().catch(() => {});
  }
  try {
    rl.close();
  } catch {}
  process.exit(exitCode);
}

process.on("unhandledRejection", () => {
  // Prevent unhandled rejections from crashing the warm runner supervisor.
});

spawnWorker();

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch (err) {
    writeMsg({
      type: "protocol_error",
      message: `invalid JSON input: ${err?.message || err}`,
    });
    return;
  }

  switch (msg.type) {
    case "ping":
      writeMsg({ type: "pong", ...(msg.id !== undefined ? { id: msg.id } : {}) });
      break;
    case "exec":
      handleExec(msg);
      break;
    case "rpc_result":
      handleRpcResult(msg);
      break;
    case "cancel":
      handleCancel(msg);
      break;
    case "shutdown":
      shutdownRunner(0, "runner shutting down");
      break;
    default:
      writeMsg({
        type: "protocol_error",
        message: `unknown message type: ${String(msg.type)}`,
      });
  }
});

rl.on("close", () => {
  shutdownRunner(0, "stdin closed");
});
