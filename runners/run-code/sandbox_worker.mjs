import crypto from "node:crypto";
import path from "node:path";
import vm from "node:vm";
import { parentPort, workerData } from "node:worker_threads";
import { omittedKeys, projectToolResult } from "./model_view.mjs";
import { SANDBOX_BOOTSTRAP_SCRIPT } from "./sandbox_bootstrap.mjs";

const hostTextEncoder = new TextEncoder();

const MAX_LOG_LINES = 500;
const MAX_LOG_CHARS = 256 * 1024;
const MAX_RETURN_BYTES = 256 * 1024;
const DEFAULT_TIMEOUT_MS = 30_000;
// The name of the script in stack traces.
const SCRIPT_NAME = "run_code.mjs";

const workerGen = Number(workerData?.workerGen) || 1;
let activeCall = null;
let rpcSeq = 0;

function sendToParent(obj) {
  parentPort?.postMessage(obj);
}

function safeJsonClone(val) {
  if (val === undefined) return undefined;
  try {
    return JSON.parse(JSON.stringify(val));
  } catch {
    return String(val);
  }
}

/**
 * Split a stack trace into the text of the error and the frames of the script. The other frames belong to Node and to
 * this runner: they say nothing to the model and hold local paths.
 */
function readStack(stack, message) {
  const at = message ? stack.indexOf(message) : -1;
  const end = at < 0 ? 0 : at + message.length;
  const firstFrame = stack.slice(end).search(/\n\s+at /);
  if (firstFrame < 0) return { text: stack, frames: [] };
  const lines = stack.slice(end + firstFrame + 1).split("\n");
  const isOfScript = (line) => line.includes(`${SCRIPT_NAME}:`) && !line.includes(activeCall?.wrapperEnd);
  return { text: stack.slice(0, end + firstFrame), frames: lines.map((line) => line.trim()).filter(isOfScript) };
}

const AWAIT_HINT = "Add `await`; for loops use Promise.all or for...of instead of forEach(async ...).";

function countTools(tools) {
  const counts = new Map();
  for (const tool of tools) counts.set(tool, (counts.get(tool) ?? 0) + 1);
  return [...counts].map(([tool, n]) => (n > 1 ? `${tool} x${n}` : tool)).join(", ");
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
  if (state.cryptoObjs) state.cryptoObjs.clear();
  if (state.urls) state.urls.clear();
  if (state.urlSearchParams) state.urlSearchParams.clear();
  if (state.textDecoders) state.textDecoders.clear();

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

function serializeHostError(err) {
  return JSON.stringify({
    ok: false,
    name: err?.name || "Error",
    code: err?.code,
    message: err?.message || String(err),
  });
}

function isCallMutable(state) {
  return state.active && !state.revoked && !state.draining;
}

const USP_MUTATING_OPS = new Set(["append", "delete", "set", "sort"]);
const CRYPTO_MUTATING_OPS = new Set(["createHash", "createHmac", "update", "digest", "copy"]);

function buildSandbox(state) {
  function hostBridge(op, a, b, c, d) {
    switch (op) {
      case "callId":
        return state.callId;

      case "checkActive":
        if (!isCallMutable(state)) {
          state.revokedLateIpc += 1;
          return false;
        }
        return true;

      case "onAbort":
        if (!isCallMutable(state)) return false;
        if (typeof a === "function") {
          state.guestAbortCb = a;
        }
        return true;

      case "log": {
        if (!isCallMutable(state)) return false;
        const level = typeof a === "string" ? a : "log";
        const remaining = MAX_LOG_CHARS - state.logChars;
        if (state.logs.length >= MAX_LOG_LINES || remaining <= 0) {
          state.droppedLogCalls += 1;
          if (level === "error") state.droppedErrorCalls += 1;
          return false;
        }
        const text = typeof b === "string" ? b : String(b ?? "");
        const prefix = level === "log" ? "" : `[${level}] `;
        let line;
        let truncated = false;
        if (prefix.length >= remaining) {
          line = prefix.slice(0, remaining);
          truncated = true;
        } else if (text.length > remaining - prefix.length) {
          line = prefix + text.slice(0, remaining - prefix.length);
          truncated = true;
        } else {
          line = prefix + text;
        }
        if (truncated) state.logsTruncated = true;
        state.logs.push(line);
        state.logChars += line.length;
        sendToParent({
          type: "log_line",
          call_id: state.callId,
          line,
          truncated,
        });
        return true;
      }

      case "rpc": {
        if (!isCallMutable(state)) {
          state.revokedLateIpc += 1;
          if (state.draining && typeof a === "string") state.lateCalls.push(a);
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
        const reqId = `req_${workerGen}_${++rpcSeq}`;
        state.pendingRpc.set(reqId, { tool, callback });
        sendToParent({
          type: "rpc_call",
          req_id: reqId,
          call_id: state.callId,
          tool,
          args: parsedArgs ?? {},
        });
        return true;
      }

      case "setTimeout": {
        if (!isCallMutable(state)) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const delay = typeof a === "number" && Number.isFinite(a) ? a : 0;
        const fn = typeof b === "function" ? b : () => {};
        const id = ++state.timerSeq;
        const handle = setTimeout(() => {
          state.timers.delete(id);
          if (!isCallMutable(state)) {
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
        if (!isCallMutable(state)) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const delay = typeof a === "number" && Number.isFinite(a) ? a : 0;
        const fn = typeof b === "function" ? b : () => {};
        const id = ++state.timerSeq;
        const handle = setInterval(() => {
          if (!isCallMutable(state)) {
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
        if (!isCallMutable(state)) {
          state.revokedLateTimers += 1;
          return 0;
        }
        const fn = typeof a === "function" ? a : () => {};
        const id = ++state.timerSeq;
        const handle = setImmediate(() => {
          state.timers.delete(id);
          if (!isCallMutable(state)) {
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
        if (!isCallMutable(state)) {
          state.revokedLateTimers += 1;
          return false;
        }
        const fn = typeof a === "function" ? a : () => {};
        queueMicrotask(() => {
          if (!isCallMutable(state)) {
            state.revokedLateTimers += 1;
            return;
          }
          try {
            fn();
          } catch {
            // microtask callback errors cannot crash warm worker
          }
        });
        return true;
      }

      case "pathInfo":
        return JSON.stringify({
          sep: path.sep,
          delimiter: path.delimiter,
          hasMatchesGlob: typeof path.matchesGlob === "function",
          posix: {
            sep: path.posix.sep,
            delimiter: path.posix.delimiter,
            hasMatchesGlob: typeof path.posix.matchesGlob === "function",
          },
          win32: {
            sep: path.win32.sep,
            delimiter: path.win32.delimiter,
            hasMatchesGlob: typeof path.win32.matchesGlob === "function",
          },
        });

      case "pathCall": {
        try {
          const target = a === "posix" ? path.posix : a === "win32" ? path.win32 : path;
          const args = JSON.parse(c || "[]");
          const value = target[b](...args);
          return JSON.stringify({ ok: true, value });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "bufFromString": {
        try {
          const b64 = Buffer.from(a, b).toString("base64");
          return JSON.stringify({ ok: true, b64 });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "bufToString": {
        try {
          const value = Buffer.from(a, "base64").toString(b);
          return JSON.stringify({ ok: true, value });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "bufByteLength": {
        try {
          const value = Buffer.byteLength(a, b);
          return JSON.stringify({ ok: true, value });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "bufWrite": {
        try {
          const len = Math.max(0, Number(b) || 0);
          const tmp = Buffer.alloc(len);
          const written = tmp.write(a, 0, len, c);
          return JSON.stringify({
            ok: true,
            written,
            b64: tmp.subarray(0, written).toString("base64"),
          });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "bufIsEncoding":
        return Buffer.isEncoding(a);

      case "atob": {
        try {
          return JSON.stringify({ ok: true, value: atob(a) });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "btoa": {
        try {
          return JSON.stringify({ ok: true, value: btoa(a) });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "textEncode":
        return Buffer.from(String(a), "utf8").toString("base64");

      case "textEncodeInto": {
        const buf = new Uint8Array(Math.max(0, Number(b) || 0));
        const res = hostTextEncoder.encodeInto(String(a), buf);
        return JSON.stringify({
          read: res.read,
          written: res.written,
          b64: Buffer.from(buf.subarray(0, res.written)).toString("base64"),
        });
      }

      case "textDecoderNew": {
        try {
          if (!isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          const dec = new TextDecoder(a, JSON.parse(b || "{}"));
          const id = ++state.handleSeq;
          state.textDecoders.set(id, dec);
          return JSON.stringify({
            ok: true,
            id,
            encoding: dec.encoding,
            fatal: dec.fatal,
            ignoreBOM: dec.ignoreBOM,
          });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "textDecoderDecode": {
        try {
          const dec = state.textDecoders.get(a);
          if (!dec) throw new TypeError("Invalid TextDecoder handle");
          const bytes = b ? Buffer.from(b, "base64") : new Uint8Array(0);
          const value = dec.decode(bytes, c ? { stream: true } : undefined);
          return JSON.stringify({ ok: true, value });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "urlNew": {
        try {
          if (!isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          const u = b ? new URL(a, c) : new URL(a);
          const urlId = ++state.handleSeq;
          const uspId = ++state.handleSeq;
          state.urls.set(urlId, u);
          state.urlSearchParams.set(uspId, u.searchParams);
          return JSON.stringify({ ok: true, urlId, uspId });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "urlCanParse":
        return b ? URL.canParse(a, c) : URL.canParse(a);

      case "urlParse": {
        try {
          if (!isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          const u = b ? URL.parse(a, c) : URL.parse(a);
          if (!u) return JSON.stringify({ ok: true, found: false });
          const urlId = ++state.handleSeq;
          const uspId = ++state.handleSeq;
          state.urls.set(urlId, u);
          state.urlSearchParams.set(uspId, u.searchParams);
          return JSON.stringify({ ok: true, found: true, urlId, uspId });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "urlProp": {
        try {
          if (c && !isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          const u = state.urls.get(a);
          if (!u) throw new TypeError("Invalid URL handle");
          if (c) {
            u[b] = d;
            return JSON.stringify({ ok: true });
          }
          return JSON.stringify({ ok: true, value: u[b] });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "uspNew": {
        try {
          if (!isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          let usp;
          if (a === "empty") usp = new URLSearchParams();
          else if (a === "string") usp = new URLSearchParams(JSON.parse(b));
          else if (a === "entries") usp = new URLSearchParams(JSON.parse(b));
          else if (a === "record") usp = new URLSearchParams(JSON.parse(b));
          else usp = new URLSearchParams();
          const id = ++state.handleSeq;
          state.urlSearchParams.set(id, usp);
          return JSON.stringify({ ok: true, id });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "uspOp": {
        try {
          if (USP_MUTATING_OPS.has(b) && !isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          const usp = state.urlSearchParams.get(a);
          if (!usp) throw new TypeError("Invalid URLSearchParams handle");
          if (b === "__size__") return JSON.stringify({ ok: true, value: usp.size });
          if (b === "__entries__") return JSON.stringify({ ok: true, value: Array.from(usp.entries()) });
          const args = JSON.parse(c || "[]");
          const value = usp[b](...args);
          return JSON.stringify({ ok: true, value });
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "cryptoOp": {
        try {
          if (CRYPTO_MUTATING_OPS.has(a) && !isCallMutable(state)) {
            throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
          }
          if (a === "createHash") {
            const hObj = crypto.createHash(b);
            const id = ++state.handleSeq;
            state.cryptoObjs.set(id, hObj);
            return JSON.stringify({ ok: true, id });
          }
          if (a === "createHmac") {
            const key = d ? Buffer.from(c, "base64") : c;
            const hObj = crypto.createHmac(b, key);
            const id = ++state.handleSeq;
            state.cryptoObjs.set(id, hObj);
            return JSON.stringify({ ok: true, id });
          }
          if (a === "update") {
            const hObj = state.cryptoObjs.get(b);
            if (!hObj) throw new TypeError("Invalid crypto Hash/Hmac handle");
            const opts = JSON.parse(d || "{}");
            const data = opts.isB64 ? Buffer.from(c, "base64") : c;
            if (opts.enc !== undefined) hObj.update(data, opts.enc);
            else hObj.update(data);
            return JSON.stringify({ ok: true });
          }
          if (a === "digest") {
            const hObj = state.cryptoObjs.get(b);
            if (!hObj) throw new TypeError("Invalid crypto Hash/Hmac handle");
            if (c !== undefined) {
              return JSON.stringify({ ok: true, isB64: false, value: hObj.digest(c) });
            }
            return JSON.stringify({ ok: true, isB64: true, value: hObj.digest().toString("base64") });
          }
          if (a === "copy") {
            const hObj = state.cryptoObjs.get(b);
            if (!hObj) throw new TypeError("Invalid crypto Hash handle");
            const copied = hObj.copy();
            const id = ++state.handleSeq;
            state.cryptoObjs.set(id, copied);
            return JSON.stringify({ ok: true, id });
          }
          if (a === "randomUUID") {
            return JSON.stringify({ ok: true, value: crypto.randomUUID() });
          }
          if (a === "randomBytes") {
            return JSON.stringify({ ok: true, b64: crypto.randomBytes(b).toString("base64") });
          }
          if (a === "randomInt") {
            const value = c ? crypto.randomInt(b, d) : crypto.randomInt(b);
            return JSON.stringify({ ok: true, value });
          }
          if (a === "timingSafeEqual") {
            const value = crypto.timingSafeEqual(Buffer.from(b, "base64"), Buffer.from(c, "base64"));
            return JSON.stringify({ ok: true, value });
          }
          if (a === "getHashes") {
            return JSON.stringify({ ok: true, value: crypto.getHashes() });
          }
          if (a === "subtleDigest") {
            const digest = crypto
              .createHash(b)
              .update(Buffer.from(c || "", "base64"))
              .digest();
            return JSON.stringify({ ok: true, b64: digest.toString("base64") });
          }
          throw new TypeError("Unknown crypto operation: " + String(a));
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "registerToolResult": {
        if (
          isCallMutable(state) &&
          (a === "h.read" || a === "h.bash") &&
          b !== null &&
          typeof b === "object" &&
          !Array.isArray(b)
        ) {
          state.toolResultViews.set(b, a);
          return true;
        }
        return false;
      }

      case "errorText": {
        const { text, frames } = readStack(String(a), String(b));
        return [text, ...frames.map((frame) => `    ${frame}`)].join("\n");
      }

      case "omitToolKeys": {
        // As text: the sandbox must not get an object of this realm.
        const tool = a !== null && typeof a === "object" ? state.toolResultViews.get(a) : undefined;
        const omit = tool ? omittedKeys(tool, a) : [];
        return omit.length === 0 ? "" : JSON.stringify(Object.fromEntries(omit.map((key) => [key, true])));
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
  state.promiseProto = vm.runInContext("Promise.prototype", context);
  SANDBOX_BOOTSTRAP_SCRIPT.runInContext(context);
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
        stack = readStack(err.stack, message).frames.join("\n") || undefined;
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

function serializeReturnValue(state, payload) {
  const jsonValue = payload === undefined ? null : payload;
  let projectedJson;
  try {
    projectedJson = JSON.stringify(jsonValue, (_key, v) => {
      if (v !== null && typeof v === "object") {
        const tool = state.toolResultViews.get(v);
        if (tool) {
          return projectToolResult(tool, v);
        }
      }
      return v;
    });
  } catch (serErr) {
    return {
      ok: false,
      error: {
        code: "SERIALIZATION_ERROR",
        message: `return value is not JSON-serializable: ${serErr?.message || serErr}`,
      },
    };
  }
  const size = projectedJson === undefined ? 0 : Buffer.byteLength(projectedJson, "utf8");
  const projectedValue =
    size > MAX_RETURN_BYTES
      ? {
          truncated: true,
          original_bytes: size,
          max_return_bytes: MAX_RETURN_BYTES,
          note: "run_code return value exceeded the JSON byte limit; return a smaller summary",
        }
      : projectedJson === undefined
        ? null
        : JSON.parse(projectedJson);
  return { ok: true, value: projectedValue };
}

function handleExec(msg) {
  const callId = String(msg.call_id ?? "");
  const code = typeof msg.code === "string" ? msg.code : "";
  const timeoutMs =
    typeof msg.timeout_ms === "number" && Number.isFinite(msg.timeout_ms) && msg.timeout_ms > 0
      ? Math.floor(msg.timeout_ms)
      : DEFAULT_TIMEOUT_MS;

  const startNs = process.hrtime.bigint();
  const state = {
    callId,
    // The line after the script, on which the wrapper calls it.
    wrapperEnd: `${SCRIPT_NAME}:${code.split("\n").length + 1}:`,
    liveLogs: msg.live_logs === true,
    active: true,
    draining: false,
    revoked: false,
    revokedLateTimers: 0,
    revokedLateIpc: 0,
    logs: [],
    logChars: 0,
    logsTruncated: false,
    droppedLogCalls: 0,
    droppedErrorCalls: 0,
    timerSeq: 0,
    handleSeq: 0,
    cryptoObjs: new Map(),
    urls: new Map(),
    urlSearchParams: new Map(),
    textDecoders: new Map(),
    timers: new Map(),
    pendingRpc: new Map(),
    toolResultViews: new WeakMap(),
    guestAbortCb: null,
    drainTarget: null,
    settled: false,
    fail: null,
    completeDrain: null,
    running: false,
    flushed: false,
    promiseProto: null,
    unhandled: new Map(),
    lateCalls: [],
    warnings: [],
  };
  activeCall = state;

  let overallTimer = null;

  function emitResult(ok, valueOrError, drainedRpcs = null) {
    if (state.settled) return;
    state.settled = true;
    state.drainTarget = null;
    if (overallTimer) {
      clearTimeout(overallTimer);
      overallTimer = null;
    }
    deactivateCall(
      state,
      ok ? "COMPLETED" : valueOrError?.code || "FAILED",
      ok ? "completed" : valueOrError?.message || "failed",
    );
    if (activeCall === state) {
      activeCall = null;
    }
    const durationMs = Number((process.hrtime.bigint() - startNs) / 1_000_000n);
    const extraDrained = Array.isArray(drainedRpcs) && drainedRpcs.length > 0 ? { drained_rpcs: drainedRpcs } : {};
    // Cut short by a timeout or cancel: the script may keep looping in this worker.
    const extraAbandoned = state.running ? { abandoned: true } : {};
    const extraWarnings = state.warnings.length > 0 ? { warnings: state.warnings } : {};
    const extraLogTruncation =
      state.droppedLogCalls > 0 || state.logsTruncated
        ? {
            logs_truncated: true,
            dropped_log_calls: state.droppedLogCalls,
            dropped_error_calls: state.droppedErrorCalls,
          }
        : {};

    if (ok) {
      sendToParent({
        type: "exec_result",
        call_id: callId,
        ok: true,
        value: valueOrError,
        logs: state.logs,
        duration_ms: durationMs,
        revoked_late_timers: state.revokedLateTimers,
        ...extraDrained,
        ...extraAbandoned,
        ...extraWarnings,
        ...extraLogTruncation,
      });
    } else {
      sendToParent({
        type: "exec_result",
        call_id: callId,
        ok: false,
        error: valueOrError,
        logs: state.logs,
        duration_ms: durationMs,
        revoked_late_timers: state.revokedLateTimers,
        ...extraDrained,
        ...extraAbandoned,
        ...extraLogTruncation,
      });
    }
  }

  function fail(error) {
    emitResult(false, error);
  }

  // What the script never awaited, once its value is known. A lost failure or a call that never
  // ran must not read as success; a call that finished but had code waiting for it is a warning.
  function notAwaitedError() {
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

  function completeDrain() {
    if (state.settled || !state.drainTarget || !state.flushed || state.pendingRpc.size > 0) return;
    const { scriptOk, scriptSnapshot, scriptError, settledRpcs } = state.drainTarget;
    state.running = false;
    const failedRpc = settledRpcs.find((r) => !r.ok);
    const notAwaited = scriptOk && !failedRpc ? notAwaitedError() : null;
    if (scriptOk && failedRpc) {
      emitResult(false, failedRpc.error, settledRpcs);
    } else if (notAwaited) {
      emitResult(false, notAwaited, settledRpcs);
    } else if (scriptOk) {
      if (settledRpcs.length > 0) {
        state.warnings.push(
          `${settledRpcs.length} h.* call(s) were still running when the script returned (${countTools(settledRpcs.map((r) => r.tool))}). They finished, but code waiting for them never ran. ${AWAIT_HINT}`,
        );
      }
      emitResult(scriptSnapshot.ok, scriptSnapshot.ok ? scriptSnapshot.value : scriptSnapshot.error, settledRpcs);
    } else {
      emitResult(false, scriptError, settledRpcs);
    }
  }

  function onScriptSettled(scriptOk, scriptPayload) {
    if (state.settled || state.draining) return;
    // Drain all already-issued in-flight RPCs (bounded by overallTimer / cancel)
    // while blocking any new timers, logs, host mutations, or new h.* RPCs.
    state.draining = true;
    const waitingTimers = state.timers.size;
    state.revokedLateTimers += waitingTimers;
    clearTimers(state);
    const scriptSnapshot = scriptOk ? serializeReturnValue(state, scriptPayload) : null;
    // A Promise.race with a timeout leaves a timer behind as well, so only a script without any output gets the note.
    if (waitingTimers > 0 && state.logs.length === 0 && scriptSnapshot?.ok && scriptSnapshot.value === null) {
      state.warnings.push(
        `${waitingTimers} timer(s) were still waiting when the script returned, so their code never ran. Await them, e.g. await new Promise((resolve) => setTimeout(resolve, ms)).`,
      );
    }
    state.drainTarget = {
      scriptOk,
      scriptSnapshot,
      scriptError: scriptOk ? null : scriptPayload,
      settledRpcs: [],
    };
    // One macrotask later the microtask queue is empty: late calls and unhandled rejections have surfaced.
    setImmediate(() => {
      state.flushed = true;
      completeDrain();
    });
  }

  state.fail = fail;
  state.completeDrain = completeDrain;

  overallTimer = setTimeout(() => {
    emitResult(false, {
      code: "TIMEOUT",
      message: `run_code exceeded timeout of ${timeoutMs}ms`,
    });
  }, timeoutMs);

  let context;
  let script;
  try {
    context = buildSandbox(state);
    const wrapped = `(async () => {\n${code}\n})()`;
    // The first line is the wrapper, so the script starts at line 1 only with this offset.
    script = new vm.Script(wrapped, { filename: SCRIPT_NAME, lineOffset: -1 });
  } catch (err) {
    // Node puts the place and the source line before the message.
    const place = String(err?.stack ?? "").startsWith(SCRIPT_NAME) ? err.stack.split("\n\n")[0].slice(0, 500) : "";
    emitResult(false, {
      code: err?.name === "SyntaxError" ? "SYNTAX_ERROR" : "COMPILE_ERROR",
      message: err?.message || String(err),
      ...(place ? { stack: place } : {}),
    });
    return;
  }

  let promise;
  try {
    state.running = true;
    promise = script.runInContext(context, {
      timeout: timeoutMs,
      breakOnSigint: true,
    });
  } catch (err) {
    const ser = serializeError(err);
    const codeName = err?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT" ? "TIMEOUT" : ser.code;
    emitResult(false, {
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
  if (!activeCall?.active) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const reqId = String(msg.req_id ?? "");
  const pending = activeCall.pendingRpc.get(reqId);
  if (!pending) return;
  activeCall.pendingRpc.delete(reqId);

  if (msg.ok) {
    if (activeCall.draining && activeCall.drainTarget) {
      activeCall.drainTarget.settledRpcs.push({
        req_id: reqId,
        tool: pending.tool,
        ok: true,
        value: msg.value === undefined ? null : msg.value,
      });
    } else {
      const resJson = msg.value === undefined ? undefined : JSON.stringify(msg.value);
      try {
        pending.callback(true, resJson, undefined);
      } catch {
        // ignore guest callback errors
      }
    }
  } else {
    const errObj = msg.error || {};
    const code = typeof errObj.code === "string" ? errObj.code : "TOOL_ERROR";
    let message = typeof errObj.message === "string" ? errObj.message : "tool call failed";
    // Only the gateway's regex parser can trigger this hint. Never retry the search
    // as a literal: that could turn a rejected pattern into a false zero-hit result.
    if (
      pending.tool === "h.grep" &&
      code === "INVALID_ARGUMENT" &&
      message.startsWith("invalid regex pattern '") &&
      message.includes("': regex parse error:")
    ) {
      message += "\nIf JS consumed a backslash, preserve it with String.raw, e.g. await h.grep(String.raw`foo\\(`).";
    }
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
    } else {
      try {
        pending.callback(
          false,
          undefined,
          JSON.stringify({
            code,
            message,
            ...(detailJson !== undefined ? { detailJson } : {}),
          }),
        );
      } catch {
        // ignore guest callback errors
      }
    }
  }

  if (activeCall?.draining && activeCall.pendingRpc.size === 0 && !activeCall.settled) {
    activeCall.completeDrain?.();
  }
}

function handleCancel(msg) {
  if (!activeCall) return;
  if (msg.call_id && msg.call_id !== activeCall.callId) return;
  const code = typeof msg.code === "string" && msg.code ? msg.code : "CANCELLED";
  const reason = typeof msg.reason === "string" ? msg.reason : "cancelled by host";
  activeCall.fail?.({
    code,
    message: reason,
  });
}

process.on("unhandledRejection", (reason, promise) => {
  // Never let a dangling promise crash the warm worker; completeDrain reports those of the running script.
  const call = activeCall;
  if (call && !call.settled && Object.getPrototypeOf(promise) === call.promiseProto) {
    call.unhandled.set(promise, serializeError(reason));
  }
});

process.on("rejectionHandled", (promise) => {
  activeCall?.unhandled.delete(promise);
});

parentPort?.on("message", (msg) => {
  if (!msg || typeof msg !== "object") return;
  switch (msg.type) {
    case "exec":
      handleExec(msg);
      break;
    case "rpc_result":
      handleRpcResult(msg);
      break;
    case "cancel":
      handleCancel(msg);
      break;
    default:
      break;
  }
});

sendToParent({ type: "ready" });
