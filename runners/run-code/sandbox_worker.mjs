import vm from "node:vm";
import { parentPort } from "node:worker_threads";
import { callGuest, createCall, sendToParent } from "./call.mjs";
import { SCRIPT_NAME, serializeError } from "./errors.mjs";
import { createBridge } from "./host/bridge.mjs";
import { clearTimers } from "./host/timers.mjs";
import { projectToolResult } from "./model_view.mjs";
import { SANDBOX_BOOTSTRAP_SCRIPT } from "./sandbox_bootstrap.mjs";

const MAX_RETURN_BYTES = 256 * 1024;

const AWAIT_HINT = "Add `await`; for loops use Promise.all or for...of instead of forEach(async ...).";

let activeCall = null;

function countTools(tools) {
  const counts = new Map();
  for (const tool of tools) counts.set(tool, (counts.get(tool) ?? 0) + 1);
  return [...counts].map(([tool, n]) => (n > 1 ? `${tool} x${n}` : tool)).join(", ");
}

/** Ends the call and sends its result, `{ ok: true, value }` or `{ ok: false, error }`. Only the first end counts. */
function finish(state, outcome, drainedRpcs = []) {
  if (state.phase === "ended") return;
  state.phase = "ended";
  clearTimeout(state.timer);
  clearTimers(state);
  activeCall = null;
  sendToParent({
    type: "exec_result",
    call_id: state.callId,
    ...outcome,
    logs: state.logs,
    duration_ms: Number((process.hrtime.bigint() - state.startNs) / 1_000_000n),
    revoked_late_timers: state.revokedLateTimers,
    ...(drainedRpcs.length > 0 ? { drained_rpcs: drainedRpcs } : {}),
    // Cut short by a timeout or cancel.
    ...(state.isLoose ? { abandoned: true } : {}),
    ...(outcome.ok && state.warnings.length > 0 ? { warnings: state.warnings } : {}),
    ...(state.droppedLogCalls > 0 || state.logsTruncated
      ? {
          logs_truncated: true,
          dropped_log_calls: state.droppedLogCalls,
          dropped_error_calls: state.droppedErrorCalls,
        }
      : {}),
  });
}

function fail(state, error, drainedRpcs) {
  finish(state, { ok: false, error }, drainedRpcs);
}

/** What the script returned, with its tool results shortened, as the outcome of the call. */
function returnOutcome(state, returned) {
  // Always the same view of a result: one that contains itself has to end as a circle.
  const views = new Map();
  let json;
  try {
    json = JSON.stringify(returned ?? null, (_key, v) => {
      const tool = v !== null && typeof v === "object" ? state.toolResultViews.get(v) : undefined;
      if (!tool) return v;
      if (!views.has(v)) views.set(v, projectToolResult(tool, v));
      return views.get(v);
    });
  } catch (err) {
    const message = `return value is not JSON-serializable: ${err?.message || err}`;
    return { ok: false, error: { code: "SERIALIZATION_ERROR", message } };
  }
  if (json === undefined) return { ok: true, value: null };
  const size = Buffer.byteLength(json, "utf8");
  if (size <= MAX_RETURN_BYTES) return { ok: true, value: JSON.parse(json) };
  return {
    ok: true,
    value: {
      truncated: true,
      original_bytes: size,
      max_return_bytes: MAX_RETURN_BYTES,
      note: "run_code return value exceeded the JSON byte limit; return a smaller summary",
    },
  };
}

/**
 * What the script never awaited, once its value is known. A lost failure or a call that never ran must not read as
 * success; a call that finished but had code waiting for it is a warning.
 */
function notAwaitedError(state) {
  for (const error of state.unhandled.values()) {
    if (error.code === "CALL_REVOKED") continue; // reported below with the tool names
    return {
      ...error,
      message: `${error.message}\nNothing awaited this, so the script went on without it. ${AWAIT_HINT}`,
    };
  }
  if (state.lateCalls.length === 0) return null;
  return {
    code: "CALL_NOT_AWAITED",
    message: `${countTools(state.lateCalls)} was called after the script had returned, so it did not run. ${AWAIT_HINT}`,
  };
}

/** Ends a call whose script is done, once the tool calls that were still running are done too. */
function completeDrain(state) {
  if (state.phase === "ended" || !state.flushed || state.pendingRpc.size > 0) return;
  const { returned, outcome, settledRpcs } = state.drainTarget;
  state.isLoose = false;
  if (returned) {
    const error = settledRpcs.find((rpc) => !rpc.ok)?.error ?? notAwaitedError(state);
    if (error) {
      fail(state, error, settledRpcs);
      return;
    }
    if (settledRpcs.length > 0) {
      state.warnings.push(
        `${settledRpcs.length} h.* call(s) were still running when the script returned (${countTools(settledRpcs.map((rpc) => rpc.tool))}). They finished, but code waiting for them never ran. ${AWAIT_HINT}`,
      );
    }
  }
  finish(state, outcome, settledRpcs);
}

/** The script has returned or thrown. Tool calls under way go on to their end; nothing new starts. */
function onScriptSettled(state, returned, value) {
  if (state.phase !== "running") return;
  state.phase = "draining";
  const waitingTimers = state.timers.size;
  state.revokedLateTimers += waitingTimers;
  clearTimers(state);
  const outcome = returned
    ? returnOutcome(state, value)
    : { ok: false, error: serializeError(value, state.wrapperEnd) };
  // A Promise.race with a timeout leaves a timer behind as well, so only a script without any output gets the note.
  if (waitingTimers > 0 && state.logs.length === 0 && outcome.ok && outcome.value === null) {
    state.warnings.push(
      `${waitingTimers} timer(s) were still waiting when the script returned, so their code never ran. Await them, e.g. await new Promise((resolve) => setTimeout(resolve, ms)).`,
    );
  }
  state.drainTarget = { returned, outcome, settledRpcs: [] };
  // One macrotask later the microtask queue is empty: late calls and unhandled rejections have surfaced.
  setImmediate(() => {
    state.flushed = true;
    completeDrain(state);
  });
}

function buildSandbox(state) {
  const context = vm.createContext(vm.constants.DONT_CONTEXTIFY, {
    name: `run_code:${state.callId}`,
    codeGeneration: { strings: true, wasm: false },
  });
  Object.defineProperty(context, "__harnessBridge", {
    value: createBridge(state),
    configurable: true,
    enumerable: false,
    writable: true,
  });
  state.promiseProto = vm.runInContext("Promise.prototype", context);
  SANDBOX_BOOTSTRAP_SCRIPT.runInContext(context);
  return context;
}

function handleExec({ call_id: callId, code, timeout_ms: timeoutMs }) {
  const state = createCall(callId, code);
  activeCall = state;
  state.timer = setTimeout(() => {
    fail(state, { code: "TIMEOUT", message: `run_code exceeded timeout of ${timeoutMs}ms` });
  }, timeoutMs);

  let context;
  let script;
  try {
    context = buildSandbox(state);
    // The first line is the wrapper, so the script starts at line 1 only with this offset.
    script = new vm.Script(`(async () => {\n${code}\n})()`, { filename: SCRIPT_NAME, lineOffset: -1 });
  } catch (err) {
    // Node puts the place and the source line before the message.
    const place = String(err?.stack ?? "").startsWith(SCRIPT_NAME) ? err.stack.split("\n\n")[0].slice(0, 500) : "";
    fail(state, {
      code: err?.name === "SyntaxError" ? "SYNTAX_ERROR" : "COMPILE_ERROR",
      message: err?.message || String(err),
      ...(place ? { stack: place } : {}),
    });
    return;
  }

  let promise;
  try {
    state.isLoose = true;
    promise = script.runInContext(context, { timeout: timeoutMs, breakOnSigint: true });
  } catch (err) {
    const error = serializeError(err, state.wrapperEnd);
    fail(state, err?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT" ? { ...error, code: "TIMEOUT" } : error);
    return;
  }
  promise.then(
    (value) => onScriptSettled(state, true, value),
    (err) => onScriptSettled(state, false, err),
  );
}

/** The error of a tool as the script gets it. */
function toolError(tool, { code, message, detail }) {
  // Only the gateway's regex parser can trigger this hint. Never retry the search as a literal: that could turn a
  // rejected pattern into a false zero-hit result.
  const isRegexError = message.startsWith("invalid regex pattern '") && message.includes("': regex parse error:");
  const hint =
    tool === "h.grep" && code === "INVALID_ARGUMENT" && isRegexError
      ? "\nIf JS consumed a backslash, preserve it with String.raw, e.g. await h.grep(String.raw`foo\\(`)."
      : "";
  return { code, message: message + hint, ...(detail === undefined || detail === null ? {} : { detail }) };
}

function handleRpcResult(msg) {
  const state = activeCall;
  if (msg.call_id !== state?.callId) return;
  const { tool, callback } = state.pendingRpc.get(msg.req_id);
  state.pendingRpc.delete(msg.req_id);
  const error = msg.ok ? null : toolError(tool, msg.error);
  if (state.phase === "draining") {
    const outcome = error ? { ok: false, error } : { ok: true, value: msg.value ?? null };
    state.drainTarget.settledRpcs.push({ req_id: msg.req_id, tool, ...outcome });
    completeDrain(state);
  } else if (error) {
    callGuest(callback, undefined, JSON.stringify(error));
  } else {
    callGuest(callback, JSON.stringify(msg.value ?? null));
  }
}

function handleCancel({ call_id: callId, code, reason }) {
  if (callId === activeCall?.callId) fail(activeCall, { code, message: reason });
}

// Never let a dangling promise crash the warm worker; completeDrain reports those of the running script.
process.on("unhandledRejection", (reason, promise) => {
  const call = activeCall;
  if (call && Object.getPrototypeOf(promise) === call.promiseProto) {
    call.unhandled.set(promise, serializeError(reason, call.wrapperEnd));
  }
});

process.on("rejectionHandled", (promise) => {
  activeCall?.unhandled.delete(promise);
});

const HANDLERS = { exec: handleExec, rpc_result: handleRpcResult, cancel: handleCancel };

parentPort.on("message", (msg) => HANDLERS[msg.type](msg));

sendToParent({ type: "ready" });
