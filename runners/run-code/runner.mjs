import crypto from "node:crypto";
import path from "node:path";
import readline from "node:readline";
import util from "node:util";
import vm from "node:vm";

const MAX_LOG_LINES = 500;
const MAX_LOG_CHARS = 256 * 1024;
const DEFAULT_TIMEOUT_MS = 30_000;

let activeCall = null;
let rpcSeq = 0;

function writeMsg(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
}

function makeCodedError(code, message, detail) {
  const err = new Error(message);
  err.name = code;
  err.code = code;
  if (detail !== undefined) {
    err.detail = detail;
  }
  return err;
}

function makeRevokedError(state) {
  return makeCodedError(
    "CALL_REVOKED",
    `call '${state.callId}' has finished or been cancelled; late IPC is forbidden`,
  );
}

function makeUnsupportedError(method, detail) {
  return makeCodedError(
    "CAPABILITY_UNSUPPORTED",
    `CAPABILITY_UNSUPPORTED: ${method} is not available (${detail})`,
    { method, detail },
  );
}

function safeFormatArgs(args) {
  return util.format(...args);
}

function createSafePath() {
  return Object.freeze({
    sep: path.sep,
    delimiter: path.delimiter,
    posix: path.posix,
    win32: path.win32,
    join: path.join,
    resolve: path.resolve,
    dirname: path.dirname,
    basename: path.basename,
    extname: path.extname,
    normalize: path.normalize,
    relative: path.relative,
    isAbsolute: path.isAbsolute,
    parse: path.parse,
    format: path.format,
  });
}

function createSafeCrypto() {
  return Object.freeze({
    randomUUID: () => crypto.randomUUID(),
    randomBytes: (size) => crypto.randomBytes(size),
    createHash: (alg, opts) => crypto.createHash(alg, opts),
    createHmac: (alg, key, opts) => crypto.createHmac(alg, key, opts),
    getRandomValues: (arr) => crypto.webcrypto.getRandomValues(arr),
    subtle: crypto.webcrypto.subtle,
  });
}

function deactivateCall(state, reason) {
  if (!state.active) return;
  state.active = false;
  state.revoked = true;

  for (const timer of state.timeouts) {
    clearTimeout(timer);
  }
  state.timeouts.clear();

  for (const timer of state.intervals) {
    clearInterval(timer);
  }
  state.intervals.clear();

  for (const timer of state.immediates) {
    clearImmediate(timer);
  }
  state.immediates.clear();

  try {
    state.abortController.abort(makeCodedError(reason || "CALL_REVOKED", reason || "call ended"));
  } catch {
    // ignore abort listener errors
  }

  for (const [reqId, pending] of state.pendingRpc.entries()) {
    state.pendingRpc.delete(reqId);
    pending.reject(makeRevokedError(state));
  }
}

function buildHostApi(state) {
  function invokeHost(tool, args) {
    if (!state.active || state.revoked) {
      state.revokedLateIpc += 1;
      return Promise.reject(makeRevokedError(state));
    }
    const reqId = `req_${++rpcSeq}`;
    return new Promise((resolve, reject) => {
      state.pendingRpc.set(reqId, { resolve, reject });
      writeMsg({
        type: "rpc_call",
        req_id: reqId,
        call_id: state.callId,
        tool,
        args: args ?? {},
      });
    });
  }

  async function unsupported(method, detail) {
    if (!state.active || state.revoked) {
      state.revokedLateIpc += 1;
      throw makeRevokedError(state);
    }
    throw makeUnsupportedError(method, detail);
  }

  const h = {
    signal: state.abortController.signal,
    read(filePath, opts = {}) {
      const payload = { path: filePath };
      if (opts && typeof opts === "object") {
        if (opts.start !== undefined) payload.start = opts.start;
        if (opts.end !== undefined) payload.end = opts.end;
        if (opts.outline_only !== undefined) payload.outline_only = Boolean(opts.outline_only);
      }
      return invokeHost("h.read", payload);
    },
    grep(pattern, opts = {}) {
      const payload = { pattern };
      if (opts && typeof opts === "object") {
        if (opts.path !== undefined) payload.path = opts.path;
        if (opts.glob !== undefined) payload.glob = opts.glob;
        if (opts.context_lines !== undefined) payload.context_lines = opts.context_lines;
        if (opts.max_matches !== undefined) payload.max_matches = opts.max_matches;
      }
      return invokeHost("h.grep", payload);
    },
    glob(pattern, opts = {}) {
      const payload = { pattern };
      if (opts && typeof opts === "object") {
        if (opts.path !== undefined) payload.path = opts.path;
        if (opts.max_files !== undefined) payload.max_files = opts.max_files;
      }
      return invokeHost("h.glob", payload);
    },
    edit(filePathOrObj, edits, optsOrRev) {
      let payload;
      if (filePathOrObj && typeof filePathOrObj === "object" && !Array.isArray(filePathOrObj)) {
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
    write(filePath, content, opts = {}) {
      const payload = { path: filePath, content };
      if (opts && typeof opts === "object") {
        if (opts.expected_rev !== undefined) payload.expected_rev = opts.expected_rev;
        if (opts.force !== undefined) payload.force = Boolean(opts.force);
      }
      return invokeHost("h.write", payload);
    },
    bash(cmd, opts = {}) {
      const payload = { cmd };
      if (opts && typeof opts === "object") {
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.timeout_ms !== undefined) payload.timeout_ms = opts.timeout_ms;
        if (opts.shell !== undefined) payload.shell = opts.shell;
      }
      return invokeHost("h.bash", payload);
    },
    daemon_start(id, cmd, opts = {}) {
      const payload = { id, cmd };
      if (opts && typeof opts === "object") {
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.shell !== undefined) payload.shell = opts.shell;
        if (opts.max_log_lines !== undefined) payload.max_log_lines = opts.max_log_lines;
        if (opts.port !== undefined) payload.port = opts.port;
      }
      return invokeHost("h.daemon_start", payload);
    },
    daemon_logs(id, opts = {}) {
      const payload = { id };
      if (opts && typeof opts === "object" && opts.lines !== undefined) {
        payload.lines = opts.lines;
      }
      return invokeHost("h.daemon_logs", payload);
    },
    daemon_stop(id) {
      return invokeHost("h.daemon_stop", { id });
    },
    mcp_list() {
      return unsupported("h.mcp_list", "MCP client subsystem is not wired yet");
    },
    mcp_call(_server, _tool, _args) {
      return unsupported("h.mcp_call", "MCP client subsystem is not wired yet");
    },
    read_skill(_name) {
      return unsupported("h.read_skill", "skill loader subsystem is not wired yet");
    },
    ledger(_opts) {
      return unsupported("h.ledger", "ledger gateway tool is not wired yet");
    },
    history(_opts) {
      return unsupported("h.history", "history gateway tool is not wired yet");
    },
    subagent(_opts) {
      return unsupported("h.subagent", "subagent pool (W15) is not wired yet");
    },
    subagent_batch(_list) {
      return unsupported("h.subagent_batch", "subagent pool (W15) is not wired yet");
    },
  };

  return Object.freeze(h);
}

function buildSandbox(state) {
  function pushLog(level, args) {
    if (!state.active || state.revoked) return;
    if (state.logs.length >= MAX_LOG_LINES || state.logChars >= MAX_LOG_CHARS) return;
    const text = safeFormatArgs(args);
    const line = level === "log" ? text : `[${level}] ${text}`;
    state.logs.push(line);
    state.logChars += line.length;
  }

  const capturedConsole = Object.freeze({
    log: (...args) => pushLog("log", args),
    info: (...args) => pushLog("info", args),
    warn: (...args) => pushLog("warn", args),
    error: (...args) => pushLog("error", args),
    debug: (...args) => pushLog("debug", args),
  });

  function wrappedSetTimeout(fn, delay = 0, ...args) {
    if (!state.active || state.revoked) {
      state.revokedLateTimers += 1;
      return 0;
    }
    if (typeof fn !== "function") {
      throw new TypeError("setTimeout callback must be a function");
    }
    const handle = setTimeout(() => {
      state.timeouts.delete(handle);
      if (!state.active || state.revoked) {
        state.revokedLateTimers += 1;
        return;
      }
      try {
        fn(...args);
      } catch {
        // post-sync timer errors cannot crash runner
      }
    }, delay);
    state.timeouts.add(handle);
    return handle;
  }

  function wrappedClearTimeout(handle) {
    if (handle) {
      state.timeouts.delete(handle);
      clearTimeout(handle);
    }
  }

  function wrappedSetInterval(fn, delay = 0, ...args) {
    if (!state.active || state.revoked) {
      state.revokedLateTimers += 1;
      return 0;
    }
    if (typeof fn !== "function") {
      throw new TypeError("setInterval callback must be a function");
    }
    const handle = setInterval(() => {
      if (!state.active || state.revoked) {
        state.revokedLateTimers += 1;
        state.intervals.delete(handle);
        clearInterval(handle);
        return;
      }
      try {
        fn(...args);
      } catch {
        // interval callback error cannot crash runner
      }
    }, delay);
    state.intervals.add(handle);
    return handle;
  }

  function wrappedClearInterval(handle) {
    if (handle) {
      state.intervals.delete(handle);
      clearInterval(handle);
    }
  }

  function wrappedSetImmediate(fn, ...args) {
    if (!state.active || state.revoked) {
      state.revokedLateTimers += 1;
      return 0;
    }
    if (typeof fn !== "function") {
      throw new TypeError("setImmediate callback must be a function");
    }
    const handle = setImmediate(() => {
      state.immediates.delete(handle);
      if (!state.active || state.revoked) {
        state.revokedLateTimers += 1;
        return;
      }
      try {
        fn(...args);
      } catch {
        // immediate error cannot crash runner
      }
    });
    state.immediates.add(handle);
    return handle;
  }

  function wrappedClearImmediate(handle) {
    if (handle) {
      state.immediates.delete(handle);
      clearImmediate(handle);
    }
  }

  function wrappedQueueMicrotask(fn) {
    if (!state.active || state.revoked) {
      state.revokedLateTimers += 1;
      return;
    }
    if (typeof fn !== "function") {
      throw new TypeError("queueMicrotask callback must be a function");
    }
    queueMicrotask(() => {
      if (!state.active || state.revoked) {
        state.revokedLateTimers += 1;
        return;
      }
      fn();
    });
  }

  const sandbox = {
    Buffer,
    URL,
    URLSearchParams,
    TextEncoder,
    TextDecoder,
    AbortController,
    AbortSignal,
    structuredClone,
    atob,
    btoa,
    console: capturedConsole,
    path: createSafePath(),
    crypto: createSafeCrypto(),
    h: buildHostApi(state),
    setTimeout: wrappedSetTimeout,
    clearTimeout: wrappedClearTimeout,
    setInterval: wrappedSetInterval,
    clearInterval: wrappedClearInterval,
    setImmediate: wrappedSetImmediate,
    clearImmediate: wrappedClearImmediate,
    queueMicrotask: wrappedQueueMicrotask,
  };

  return vm.createContext(sandbox, {
    name: `run_code:${state.callId}`,
    codeGeneration: { strings: true, wasm: false },
  });
}

function serializeError(err) {
  if (err && typeof err === "object") {
    return {
      code: typeof err.code === "string" ? err.code : typeof err.name === "string" ? err.name : "EXEC_ERROR",
      message: typeof err.message === "string" ? err.message : String(err),
      ...(typeof err.stack === "string" ? { stack: err.stack } : {}),
      ...(err.detail !== undefined ? { detail: err.detail } : {}),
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
    revoked: false,
    revokedLateTimers: 0,
    revokedLateIpc: 0,
    logs: [],
    logChars: 0,
    timeouts: new Set(),
    intervals: new Set(),
    immediates: new Set(),
    pendingRpc: new Map(),
    abortController: new AbortController(),
    settled: false,
    finish: null,
  };
  activeCall = state;

  let overallTimer = null;

  function finish(ok, payload) {
    if (state.settled) return;
    state.settled = true;
    if (overallTimer) {
      clearTimeout(overallTimer);
      overallTimer = null;
    }
    deactivateCall(state, ok ? "COMPLETED" : payload?.code || "FAILED");
    if (activeCall === state) {
      activeCall = null;
    }
    const durationMs = Number((process.hrtime.bigint() - startNs) / 1_000_000n);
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
      });
    }
  }

  state.finish = finish;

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
    const codeName =
      err?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT" ? "TIMEOUT" : serializeError(err).code;
    finish(false, {
      code: codeName,
      message: err?.message || String(err),
      ...(err?.stack ? { stack: err.stack } : {}),
    });
    return;
  }

  if (promise && typeof promise.then === "function") {
    promise.then(
      (val) => finish(true, val),
      (err) => finish(false, serializeError(err)),
    );
  } else {
    finish(true, promise);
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
    pending.resolve(msg.value);
  } else {
    const errObj = msg.error || {};
    pending.reject(
      makeCodedError(
        typeof errObj.code === "string" ? errObj.code : "TOOL_ERROR",
        typeof errObj.message === "string" ? errObj.message : "tool call failed",
        errObj.detail,
      ),
    );
  }
}

function handleCancel(msg) {
  if (!activeCall) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const reason = typeof msg.reason === "string" ? msg.reason : "cancelled by host";
  activeCall.finish?.(false, {
    code: "CANCELLED",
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
