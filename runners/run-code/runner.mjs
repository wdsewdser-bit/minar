#!/usr/bin/env node
import readline from "node:readline";
import vm from "node:vm";

const MAX_LOG_LINES = 500;
const MAX_LOG_CHARS = 256 * 1024;
const DEFAULT_TIMEOUT_MS = 30_000;

let activeCall = null;
let rpcSeq = 0;

function writeMsg(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
}

function safeJsonClone(val) {
  if (val === undefined) return undefined;
  try {
    return JSON.parse(JSON.stringify(val));
  } catch {
    return String(val);
  }
}

function clearTimers(state) {
  for (const entry of state.timers.values()) {
    if (entry.kind === "timeout") {
      clearTimeout(entry.handle);
    } else if (entry.kind === "interval") {
      clearInterval(entry.handle);
    } else if (entry.kind === "immediate") {
      clearImmediate(entry.handle);
    }
  }
  state.timers.clear();
}

function deactivateCall(state, reasonCode, reasonMessage) {
  if (!state.active && state.revoked) return;
  state.active = false;
  state.draining = false;
  state.revoked = true;

  clearTimers(state);

  if (state.guestAbortCb) {
    const cb = state.guestAbortCb;
    state.guestAbortCb = null;
    try {
      cb(reasonCode || "CALL_REVOKED", reasonMessage || "call ended");
    } catch {
      // ignore guest abort listener errors
    }
  }

  for (const [reqId, pending] of state.pendingRpc.entries()) {
    state.pendingRpc.delete(reqId);
    const errPayload = JSON.stringify({
      code: "CALL_REVOKED",
      message: `call '${state.callId}' has finished or been cancelled; late IPC is forbidden`,
    });
    try {
      pending.callback(false, undefined, errPayload);
    } catch {
      // ignore guest rejection callback errors
    }
  }
}

const SANDBOX_BOOTSTRAP = `"use strict";
(function () {
  const bridge = globalThis.__harnessBridge;
  delete globalThis.__harnessBridge;

  const _Error = Error;
  const _TypeError = TypeError;
  const _Object = Object;
  const _Object_freeze = Object.freeze;
  const _Array = Array;
  const _Array_isArray = Array.isArray;
  const _JSON_parse = JSON.parse;
  const _JSON_stringify = JSON.stringify;
  const _Promise = Promise;
  const _Set = Set;
  const _String = String;
  const _Number = Number;
  const _Boolean = Boolean;

  const callId = bridge("callId");

  function makeCodedError(code, message, detailJson) {
    const err = new _Error(message);
    err.name = code;
    err.code = code;
    if (detailJson !== undefined) {
      err.detail = _JSON_parse(detailJson);
    }
    return err;
  }

  function makeRevokedError() {
    return makeCodedError(
      "CALL_REVOKED",
      "call '" + callId + "' has finished or been cancelled; late IPC is forbidden"
    );
  }

  function makeUnsupportedError(method, detail) {
    return makeCodedError(
      "CAPABILITY_UNSUPPORTED",
      "CAPABILITY_UNSUPPORTED: " + method + " is not available (" + detail + ")",
      _JSON_stringify({ method, detail })
    );
  }

  class GuestAbortSignal {
    constructor() {
      this._aborted = false;
      this._reason = undefined;
      this._listeners = new _Set();
      this.onabort = null;
    }
    get aborted() {
      return this._aborted;
    }
    get reason() {
      return this._reason;
    }
    addEventListener(type, listener, options) {
      if (type !== "abort" || !listener) return;
      const entry = {
        listener,
        once: Boolean(options && typeof options === "object" && options.once),
      };
      this._listeners.add(entry);
    }
    removeEventListener(type, listener) {
      if (type !== "abort" || !listener) return;
      for (const entry of this._listeners) {
        if (entry.listener === listener) {
          this._listeners.delete(entry);
        }
      }
    }
    dispatchEvent(event) {
      if (!event || event.type !== "abort") return true;
      if (typeof this.onabort === "function") {
        try {
          this.onabort(event);
        } catch {}
      }
      for (const entry of _Array.from(this._listeners)) {
        if (entry.once) {
          this._listeners.delete(entry);
        }
        try {
          if (typeof entry.listener === "function") {
            entry.listener(event);
          } else if (entry.listener && typeof entry.listener.handleEvent === "function") {
            entry.listener.handleEvent(event);
          }
        } catch {}
      }
      return true;
    }
    throwIfAborted() {
      if (this._aborted) {
        throw this._reason;
      }
    }
    static abort(reason) {
      const sig = new GuestAbortSignal();
      sig._aborted = true;
      if (reason !== undefined) {
        sig._reason = reason;
      } else {
        const e = new _Error("This operation was aborted");
        e.name = "AbortError";
        sig._reason = e;
      }
      return sig;
    }
  }

  class GuestAbortController {
    constructor() {
      this.signal = new GuestAbortSignal();
    }
    abort(reason) {
      if (this.signal._aborted) return;
      this.signal._aborted = true;
      if (reason !== undefined) {
        this.signal._reason = reason;
      } else {
        const e = new _Error("This operation was aborted");
        e.name = "AbortError";
        this.signal._reason = e;
      }
      this.signal.dispatchEvent({ type: "abort", target: this.signal });
    }
  }

  const hostController = new GuestAbortController();
  bridge("onAbort", (code, msg) => {
    const e = new _Error(msg || "call aborted");
    e.name = code || "AbortError";
    e.code = code || "ABORT_ERR";
    hostController.abort(e);
  });

  function invokeHost(tool, payload) {
    let payloadJson;
    try {
      payloadJson = _JSON_stringify(payload ?? {});
      if (payloadJson === undefined) {
        payloadJson = "{}";
      }
    } catch (serErr) {
      return _Promise.reject(
        makeCodedError(
          "INVALID_ARGUMENT",
          "tool arguments are not JSON-serializable: " + (serErr && serErr.message ? serErr.message : _String(serErr))
        )
      );
    }

    return new _Promise((resolve, reject) => {
      const accepted = bridge("rpc", tool, payloadJson, (ok, resJson, errJson) => {
        if (ok) {
          if (resJson === undefined) {
            resolve(undefined);
          } else {
            try {
              resolve(_JSON_parse(resJson));
            } catch (parseErr) {
              reject(makeCodedError("IPC_ERROR", "failed to parse rpc result: " + _String(parseErr)));
            }
          }
        } else {
          let errInfo;
          try {
            errInfo = _JSON_parse(errJson);
          } catch {
            errInfo = { code: "TOOL_ERROR", message: _String(errJson) };
          }
          reject(makeCodedError(errInfo.code || "TOOL_ERROR", errInfo.message || "tool call failed", errInfo.detailJson));
        }
      });
      if (!accepted) {
        reject(makeRevokedError());
      }
    });
  }

  function unsupported(method, detail) {
    if (!bridge("checkActive")) {
      return _Promise.reject(makeRevokedError());
    }
    return _Promise.reject(makeUnsupportedError(method, detail));
  }

  function formatArg(val) {
    if (typeof val === "string") return val;
    if (val === null || val === undefined || typeof val === "number" || typeof val === "boolean" || typeof val === "bigint" || typeof val === "symbol") {
      return _String(val);
    }
    if (val instanceof _Error) {
      return val.stack || val.message || _String(val);
    }
    try {
      const s = _JSON_stringify(val);
      return s === undefined ? _String(val) : s;
    } catch {
      try {
        return _String(val);
      } catch {
        return "[Unformattable]";
      }
    }
  }

  function pushLog(level, args) {
    const parts = [];
    for (let i = 0; i < args.length; i++) {
      parts.push(formatArg(args[i]));
    }
    bridge("log", level, parts.join(" "));
  }

  const capturedConsole = _Object_freeze({
    log: function log(...args) { pushLog("log", args); },
    info: function info(...args) { pushLog("info", args); },
    warn: function warn(...args) { pushLog("warn", args); },
    error: function error(...args) { pushLog("error", args); },
    debug: function debug(...args) { pushLog("debug", args); },
  });

  const h = _Object_freeze({
    signal: hostController.signal,
    read: function read(filePath, opts = {}) {
      const payload = { path: filePath };
      if (opts && typeof opts === "object") {
        if (opts.start !== undefined) payload.start = opts.start;
        if (opts.end !== undefined) payload.end = opts.end;
        if (opts.outline_only !== undefined) payload.outline_only = _Boolean(opts.outline_only);
      }
      return invokeHost("h.read", payload);
    },
    grep: function grep(pattern, opts = {}) {
      const payload = { pattern };
      if (opts && typeof opts === "object") {
        if (opts.path !== undefined) payload.path = opts.path;
        if (opts.glob !== undefined) payload.glob = opts.glob;
        if (opts.context_lines !== undefined) payload.context_lines = opts.context_lines;
        if (opts.max_matches !== undefined) payload.max_matches = opts.max_matches;
      }
      return invokeHost("h.grep", payload);
    },
    glob: function glob(pattern, opts = {}) {
      const payload = { pattern };
      if (opts && typeof opts === "object") {
        if (opts.path !== undefined) payload.path = opts.path;
        if (opts.max_files !== undefined) payload.max_files = opts.max_files;
      }
      return invokeHost("h.glob", payload);
    },
    edit: function edit(filePathOrObj, edits, optsOrRev) {
      let payload;
      if (filePathOrObj && typeof filePathOrObj === "object" && !_Array_isArray(filePathOrObj)) {
        payload = {
          path: filePathOrObj.path,
          edits: filePathOrObj.edits,
          expected_rev: filePathOrObj.expected_rev,
        };
      } else {
        const expectedRev =
          typeof optsOrRev === "string"
            ? optsOrRev
            : optsOrRev && typeof optsOrRev === "object"
              ? optsOrRev.expected_rev
              : undefined;
        payload = {
          path: filePathOrObj,
          edits,
          expected_rev: expectedRev,
        };
      }
      return invokeHost("h.edit", payload);
    },
    write: function write(filePath, content, opts = {}) {
      const payload = { path: filePath, content };
      if (opts && typeof opts === "object") {
        if (opts.expected_rev !== undefined) payload.expected_rev = opts.expected_rev;
        if (opts.force !== undefined) payload.force = _Boolean(opts.force);
      }
      return invokeHost("h.write", payload);
    },
    bash: function bash(cmd, opts = {}) {
      const payload = { cmd };
      if (opts && typeof opts === "object") {
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.timeout_ms !== undefined) payload.timeout_ms = opts.timeout_ms;
        if (opts.shell !== undefined) payload.shell = opts.shell;
      }
      return invokeHost("h.bash", payload);
    },
    daemon_start: function daemon_start(id, cmd, opts = {}) {
      const payload = { id, cmd };
      if (opts && typeof opts === "object") {
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.shell !== undefined) payload.shell = opts.shell;
        if (opts.max_log_lines !== undefined) payload.max_log_lines = opts.max_log_lines;
        if (opts.port !== undefined) payload.port = opts.port;
      }
      return invokeHost("h.daemon_start", payload);
    },
    daemon_logs: function daemon_logs(id, opts = {}) {
      const payload = { id };
      if (opts && typeof opts === "object" && opts.lines !== undefined) {
        payload.lines = opts.lines;
      }
      return invokeHost("h.daemon_logs", payload);
    },
    daemon_stop: function daemon_stop(id) {
      return invokeHost("h.daemon_stop", { id });
    },
    mcp_list: function mcp_list() {
      return unsupported("h.mcp_list", "MCP client subsystem is not wired yet");
    },
    mcp_call: function mcp_call(_server, _tool, _args) {
      return unsupported("h.mcp_call", "MCP client subsystem is not wired yet");
    },
    read_skill: function read_skill(_name) {
      return unsupported("h.read_skill", "skill loader subsystem is not wired yet");
    },
    ledger: function ledger(_opts) {
      return unsupported("h.ledger", "ledger gateway tool is not wired yet");
    },
    history: function history(_opts) {
      return unsupported("h.history", "history gateway tool is not wired yet");
    },
    subagent: function subagent(_opts) {
      return unsupported("h.subagent", "subagent pool (W15) is not wired yet");
    },
    subagent_batch: function subagent_batch(_list) {
      return unsupported("h.subagent_batch", "subagent pool (W15) is not wired yet");
    },
  });

  function wrappedSetTimeout(fn, delay = 0, ...args) {
    if (typeof fn !== "function") {
      throw new _TypeError("setTimeout callback must be a function");
    }
    const ms = _Number(delay) || 0;
    return bridge("setTimeout", ms, () => fn(...args));
  }

  function wrappedClearTimeout(handle) {
    if (handle) {
      bridge("clearTimeout", handle);
    }
  }

  function wrappedSetInterval(fn, delay = 0, ...args) {
    if (typeof fn !== "function") {
      throw new _TypeError("setInterval callback must be a function");
    }
    const ms = _Number(delay) || 0;
    return bridge("setInterval", ms, () => fn(...args));
  }

  function wrappedClearInterval(handle) {
    if (handle) {
      bridge("clearInterval", handle);
    }
  }

  function wrappedSetImmediate(fn, ...args) {
    if (typeof fn !== "function") {
      throw new _TypeError("setImmediate callback must be a function");
    }
    return bridge("setImmediate", () => fn(...args));
  }

  function wrappedClearImmediate(handle) {
    if (handle) {
      bridge("clearImmediate", handle);
    }
  }

  function wrappedQueueMicrotask(fn) {
    if (typeof fn !== "function") {
      throw new _TypeError("queueMicrotask callback must be a function");
    }
    bridge("queueMicrotask", () => fn());
  }

  globalThis.AbortSignal = GuestAbortSignal;
  globalThis.AbortController = GuestAbortController;
  globalThis.console = capturedConsole;
  globalThis.h = h;
  globalThis.setTimeout = wrappedSetTimeout;
  globalThis.clearTimeout = wrappedClearTimeout;
  globalThis.setInterval = wrappedSetInterval;
  globalThis.clearInterval = wrappedClearInterval;
  globalThis.setImmediate = wrappedSetImmediate;
  globalThis.clearImmediate = wrappedClearImmediate;
  globalThis.queueMicrotask = wrappedQueueMicrotask;
})();
`;

function buildSandbox(state) {
  function hostBridge(op, a, b, c) {
    switch (op) {
      case "callId":
        return state.callId;

      case "checkActive":
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateIpc += 1;
          return false;
        }
        return true;

      case "onAbort":
        if (typeof a === "function") {
          state.guestAbortCb = a;
        }
        return true;

      case "log": {
        if (!state.active || state.revoked) return false;
        if (state.logs.length >= MAX_LOG_LINES || state.logChars >= MAX_LOG_CHARS) return false;
        const level = typeof a === "string" ? a : "log";
        const text = typeof b === "string" ? b : String(b ?? "");
        const line = level === "log" ? text : `[${level}] ${text}`;
        state.logs.push(line);
        state.logChars += line.length;
        return true;
      }

      case "rpc": {
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateIpc += 1;
          return false;
        }
        const tool = typeof a === "string" ? a : "";
        let parsedArgs = {};
        if (typeof b === "string" && b.length > 0) {
          try {
            parsedArgs = JSON.parse(b);
          } catch {
            parsedArgs = {};
          }
        }
        const callback = typeof c === "function" ? c : () => {};
        const reqId = `req_${++rpcSeq}`;
        state.pendingRpc.set(reqId, { tool, callback });
        writeMsg({
          type: "rpc_call",
          req_id: reqId,
          call_id: state.callId,
          tool,
          args: parsedArgs ?? {},
        });
        return true;
      }

      case "setTimeout": {
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const delay = typeof a === "number" && Number.isFinite(a) ? a : 0;
        const fn = typeof b === "function" ? b : () => {};
        const id = ++state.timerSeq;
        const handle = setTimeout(() => {
          state.timers.delete(id);
          if (!state.active || state.revoked || state.draining) {
            state.revokedLateTimers += 1;
            return;
          }
          try {
            fn();
          } catch {
            // post-sync timer errors cannot crash runner
          }
        }, delay);
        state.timers.set(id, { kind: "timeout", handle });
        return id;
      }

      case "clearTimeout": {
        const entry = state.timers.get(a);
        if (entry && entry.kind === "timeout") {
          state.timers.delete(a);
          clearTimeout(entry.handle);
        }
        return true;
      }

      case "setInterval": {
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const delay = typeof a === "number" && Number.isFinite(a) ? a : 0;
        const fn = typeof b === "function" ? b : () => {};
        const id = ++state.timerSeq;
        const handle = setInterval(() => {
          if (!state.active || state.revoked || state.draining) {
            state.revokedLateTimers += 1;
            state.timers.delete(id);
            clearInterval(handle);
            return;
          }
          try {
            fn();
          } catch {
            // interval callback error cannot crash runner
          }
        }, delay);
        state.timers.set(id, { kind: "interval", handle });
        return id;
      }

      case "clearInterval": {
        const entry = state.timers.get(a);
        if (entry && entry.kind === "interval") {
          state.timers.delete(a);
          clearInterval(entry.handle);
        }
        return true;
      }

      case "setImmediate": {
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const fn = typeof a === "function" ? a : () => {};
        const id = ++state.timerSeq;
        const handle = setImmediate(() => {
          state.timers.delete(id);
          if (!state.active || state.revoked || state.draining) {
            state.revokedLateTimers += 1;
            return;
          }
          try {
            fn();
          } catch {
            // immediate error cannot crash runner
          }
        });
        state.timers.set(id, { kind: "immediate", handle });
        return id;
      }

      case "clearImmediate": {
        const entry = state.timers.get(a);
        if (entry && entry.kind === "immediate") {
          state.timers.delete(a);
          clearImmediate(entry.handle);
        }
        return true;
      }

      case "queueMicrotask": {
        if (!state.active || state.revoked || state.draining) {
          state.revokedLateTimers += 1;
          return false;
        }
        const fn = typeof a === "function" ? a : () => {};
        queueMicrotask(() => {
          if (!state.active || state.revoked || state.draining) {
            state.revokedLateTimers += 1;
            return;
          }
          fn();
        });
        return true;
      }

      default:
        return undefined;
    }
  }

  const context = vm.createContext(
    {},
    {
      name: `run_code:${state.callId}`,
      codeGeneration: { strings: true, wasm: false },
    },
  );
  Object.defineProperty(context, "__harnessBridge", {
    value: hostBridge,
    configurable: true,
    enumerable: false,
    writable: true,
  });
  vm.runInContext(SANDBOX_BOOTSTRAP, context);
  return context;
}

function serializeError(err) {
  if (err && typeof err === "object") {
    let code = "EXEC_ERROR";
    let message = "execution failed";
    let stack;
    let detail;
    try {
      if (typeof err.code === "string" && err.code) {
        code = err.code;
      } else if (typeof err.name === "string" && err.name) {
        code = err.name;
      }
    } catch {}
    try {
      message = typeof err.message === "string" ? err.message : String(err);
    } catch {
      message = "execution failed";
    }
    try {
      if (typeof err.stack === "string") {
        stack = err.stack;
      }
    } catch {}
    try {
      if (err.detail !== undefined) {
        detail = safeJsonClone(err.detail);
      }
    } catch {}
    return {
      code,
      message,
      ...(stack !== undefined ? { stack } : {}),
      ...(detail !== undefined ? { detail } : {}),
    };
  }
  return {
    code: "EXEC_ERROR",
    message: String(err),
  };
}

function handleExec(msg) {
  const callId = String(msg.call_id ?? "");
  const code = typeof msg.code === "string" ? msg.code : "";
  const timeoutMs =
    typeof msg.timeout_ms === "number" && Number.isFinite(msg.timeout_ms) && msg.timeout_ms > 0
      ? Math.floor(msg.timeout_ms)
      : DEFAULT_TIMEOUT_MS;

  if (!callId) {
    writeMsg({
      type: "exec_result",
      call_id: callId,
      ok: false,
      error: { code: "INVALID_ARGUMENT", message: "missing call_id" },
      logs: [],
      duration_ms: 0,
      revoked_late_timers: 0,
    });
    return;
  }

  if (activeCall && activeCall.active) {
    writeMsg({
      type: "exec_result",
      call_id: callId,
      ok: false,
      error: { code: "BUSY", message: `another call '${activeCall.callId}' is already active` },
      logs: [],
      duration_ms: 0,
      revoked_late_timers: 0,
    });
    return;
  }

  const startNs = process.hrtime.bigint();
  const state = {
    callId,
    active: true,
    draining: false,
    revoked: false,
    revokedLateTimers: 0,
    revokedLateIpc: 0,
    logs: [],
    logChars: 0,
    timerSeq: 0,
    timers: new Map(),
    pendingRpc: new Map(),
    guestAbortCb: null,
    drainTarget: null,
    settled: false,
    finish: null,
    completeDrain: null,
  };
  activeCall = state;

  let overallTimer = null;

  function finish(ok, payload, drainedRpcs = null) {
    if (state.settled) return;
    state.settled = true;
    state.drainTarget = null;
    if (overallTimer) {
      clearTimeout(overallTimer);
      overallTimer = null;
    }
    deactivateCall(
      state,
      ok ? "COMPLETED" : payload?.code || "FAILED",
      ok ? "completed" : payload?.message || "failed",
    );
    if (activeCall === state) {
      activeCall = null;
    }
    const durationMs = Number((process.hrtime.bigint() - startNs) / 1_000_000n);
    const extraDrained =
      Array.isArray(drainedRpcs) && drainedRpcs.length > 0 ? { drained_rpcs: drainedRpcs } : {};

    if (ok) {
      let jsonValue = payload === undefined ? null : payload;
      try {
        JSON.stringify(jsonValue);
      } catch (serErr) {
        writeMsg({
          type: "exec_result",
          call_id: callId,
          ok: false,
          error: {
            code: "SERIALIZATION_ERROR",
            message: `return value is not JSON-serializable: ${serErr?.message || serErr}`,
          },
          logs: state.logs,
          duration_ms: durationMs,
          revoked_late_timers: state.revokedLateTimers,
          ...extraDrained,
        });
        return;
      }
      writeMsg({
        type: "exec_result",
        call_id: callId,
        ok: true,
        value: jsonValue,
        logs: state.logs,
        duration_ms: durationMs,
        revoked_late_timers: state.revokedLateTimers,
        ...extraDrained,
      });
    } else {
      writeMsg({
        type: "exec_result",
        call_id: callId,
        ok: false,
        error: payload,
        logs: state.logs,
        duration_ms: durationMs,
        revoked_late_timers: state.revokedLateTimers,
        ...extraDrained,
      });
    }
  }

  function completeDrain() {
    if (state.settled || !state.drainTarget) return;
    const { scriptOk, scriptPayload, settledRpcs } = state.drainTarget;
    const failedRpc = settledRpcs.find((r) => !r.ok);
    if (scriptOk && failedRpc) {
      finish(false, failedRpc.error, settledRpcs);
    } else {
      finish(scriptOk, scriptPayload, settledRpcs);
    }
  }

  function onScriptSettled(scriptOk, scriptPayload) {
    if (state.settled || state.draining) return;
    if (state.pendingRpc.size === 0) {
      finish(scriptOk, scriptPayload);
      return;
    }
    // Drain all already-issued in-flight RPCs (bounded by overallTimer / cancel)
    // while blocking any new timers or new h.* RPCs.
    state.draining = true;
    clearTimers(state);
    state.drainTarget = {
      scriptOk,
      scriptPayload,
      settledRpcs: [],
    };
  }

  state.finish = finish;
  state.completeDrain = completeDrain;

  overallTimer = setTimeout(() => {
    finish(false, {
      code: "TIMEOUT",
      message: `run_code exceeded timeout of ${timeoutMs}ms`,
    });
  }, timeoutMs);

  let context;
  let script;
  try {
    context = buildSandbox(state);
    const wrapped = `(async () => {\n${code}\n})()`;
    script = new vm.Script(wrapped, { filename: `run_code_${callId}.mjs` });
  } catch (err) {
    finish(false, {
      code: err?.name === "SyntaxError" ? "SYNTAX_ERROR" : "COMPILE_ERROR",
      message: err?.message || String(err),
      ...(err?.stack ? { stack: err.stack } : {}),
    });
    return;
  }

  let promise;
  try {
    promise = script.runInContext(context, {
      timeout: timeoutMs,
      breakOnSigint: true,
    });
  } catch (err) {
    const ser = serializeError(err);
    const codeName =
      err?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT" ? "TIMEOUT" : ser.code;
    finish(false, {
      code: codeName,
      message: ser.message,
      ...(ser.stack ? { stack: ser.stack } : {}),
      ...(ser.detail !== undefined ? { detail: ser.detail } : {}),
    });
    return;
  }

  if (promise && typeof promise.then === "function") {
    promise.then(
      (val) => onScriptSettled(true, val),
      (err) => onScriptSettled(false, serializeError(err)),
    );
  } else {
    onScriptSettled(true, promise);
  }
}

function handleRpcResult(msg) {
  if (!activeCall || !activeCall.active) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const reqId = String(msg.req_id ?? "");
  const pending = activeCall.pendingRpc.get(reqId);
  if (!pending) return;
  activeCall.pendingRpc.delete(reqId);

  if (msg.ok) {
    const resJson = msg.value === undefined ? undefined : JSON.stringify(msg.value);
    if (activeCall.draining && activeCall.drainTarget) {
      activeCall.drainTarget.settledRpcs.push({
        req_id: reqId,
        tool: pending.tool,
        ok: true,
        value: msg.value === undefined ? null : msg.value,
      });
    }
    try {
      pending.callback(true, resJson, undefined);
    } catch {
      // ignore guest callback errors
    }
  } else {
    const errObj = msg.error || {};
    const code = typeof errObj.code === "string" ? errObj.code : "TOOL_ERROR";
    const message = typeof errObj.message === "string" ? errObj.message : "tool call failed";
    const hasDetail = errObj.detail !== undefined && errObj.detail !== null;
    const detailJson = hasDetail ? JSON.stringify(errObj.detail) : undefined;
    const errSummary = {
      code,
      message,
      ...(hasDetail ? { detail: errObj.detail } : {}),
    };
    if (activeCall.draining && activeCall.drainTarget) {
      activeCall.drainTarget.settledRpcs.push({
        req_id: reqId,
        tool: pending.tool,
        ok: false,
        error: errSummary,
      });
    }
    try {
      pending.callback(false, undefined, JSON.stringify({
        code,
        message,
        ...(detailJson !== undefined ? { detailJson } : {}),
      }));
    } catch {
      // ignore guest callback errors
    }
  }

  if (activeCall && activeCall.draining && activeCall.pendingRpc.size === 0 && !activeCall.settled) {
    activeCall.completeDrain?.();
  }
}

function handleCancel(msg) {
  if (!activeCall) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const code = typeof msg.code === "string" && msg.code ? msg.code : "CANCELLED";
  const reason = typeof msg.reason === "string" ? msg.reason : "cancelled by host";
  activeCall.finish?.(false, {
    code,
    message: reason,
  });
}

process.on("unhandledRejection", () => {
  // Prevent dangling unawaited promises inside user scripts from crashing the warm runner.
});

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
      if (activeCall?.active) {
        activeCall.finish?.(false, { code: "CANCELLED", message: "runner shutting down" });
      }
      rl.close();
      process.exit(0);
      break;
    default:
      writeMsg({
        type: "protocol_error",
        message: `unknown message type: ${String(msg.type)}`,
      });
  }
});

rl.on("close", () => {
  if (activeCall?.active) {
    activeCall.finish?.(false, { code: "CANCELLED", message: "stdin closed" });
  }
  process.exit(0);
});

writeMsg({
  type: "ready",
  pid: process.pid,
  node_version: process.version,
});
