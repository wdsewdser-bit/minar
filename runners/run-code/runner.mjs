#!/usr/bin/env node
import crypto from "node:crypto";
import path from "node:path";
import readline from "node:readline";
import vm from "node:vm";
import { getOmittedToolKeysKind, projectToolResult } from "./model_view.mjs";

const hostTextEncoder = new TextEncoder();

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

const SANDBOX_BOOTSTRAP = `"use strict";
(function () {
  const bridge = globalThis.__harnessBridge;
  delete globalThis.__harnessBridge;

  const _Error = Error;
  const _TypeError = TypeError;
  const _RangeError = RangeError;
  const _SyntaxError = SyntaxError;
  const _ReferenceError = ReferenceError;
  const _URIError = URIError;
  const _EvalError = EvalError;
  const _Object = Object;
  const _Object_freeze = Object.freeze;
  const _Object_keys = Object.keys;
  const _Object_getPrototypeOf = Object.getPrototypeOf;
  const _Array = Array;
  const _Array_isArray = Array.isArray;
  const _JSON_parse = JSON.parse;
  const _JSON_stringify = JSON.stringify;
  const _Promise = Promise;
  const _Set = Set;
  const _Map = Map;
  const _WeakMap = WeakMap;
  const _WeakSet = WeakSet;
  const _WeakRef = typeof WeakRef !== "undefined" ? WeakRef : undefined;
  const _FinalizationRegistry = typeof FinalizationRegistry !== "undefined" ? FinalizationRegistry : undefined;
  const _Date = Date;
  const _RegExp = RegExp;
  const _Symbol = Symbol;
  const _ArrayBuffer = ArrayBuffer;
  const _SharedArrayBuffer = typeof SharedArrayBuffer !== "undefined" ? SharedArrayBuffer : undefined;
  const _DataView = DataView;
  const _Uint8Array = Uint8Array;
  const _Int8Array = Int8Array;
  const _Uint8ClampedArray = Uint8ClampedArray;
  const _Int16Array = Int16Array;
  const _Uint16Array = Uint16Array;
  const _Int32Array = Int32Array;
  const _Uint32Array = Uint32Array;
  const _Float32Array = Float32Array;
  const _Float64Array = Float64Array;
  const _BigInt64Array = typeof BigInt64Array !== "undefined" ? BigInt64Array : undefined;
  const _BigUint64Array = typeof BigUint64Array !== "undefined" ? BigUint64Array : undefined;
  const _Math_min = Math.min;
  const _Math_max = Math.max;
  const _Math_trunc = Math.trunc;
  const _Number = Number;
  const _Number_isFinite = Number.isFinite;
  const _String = String;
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
              const parsed = _JSON_parse(resJson);
              if (tool === "h.read_many" && _Array_isArray(parsed)) {
                for (const item of parsed) bridge("registerToolResult", "h.read", item);
              }
              if ((tool === "h.read" || tool === "h.bash" || tool === "h.grep") && parsed !== null && typeof parsed === "object" && !_Array_isArray(parsed)) {
                bridge("registerToolResult", tool, parsed);
              }
              resolve(parsed);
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

  function cloneOmit(obj, kind) {
    const out = {};
    const keys = _Object_keys(obj);
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (kind === 1 && k === "content") continue;
      if (kind === 2 && (k === "stdout" || k === "stderr")) continue;
      out[k] = obj[k];
    }
    return out;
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
      const s = _JSON_stringify(val, function (_key, v) {
        if (v !== null && typeof v === "object") {
          const kind = bridge("omitToolKeys", v);
          if (kind === 1 || kind === 2) {
            return cloneOmit(v, kind);
          }
        }
        return v;
      });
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
    read_many: function read_many(files) {
      if (!_Array_isArray(files) || !files.length || files.length > 64) {
        return _Promise.reject(makeCodedError("INVALID_ARGUMENT", "read_many expects 1..64 files"));
      }
      const reads = [];
      for (const file of files) reads.push(typeof file === "string" ? { path: file } : file);
      return invokeHost("h.read_many", { reads });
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
    subagent_wait: function subagent_wait({ names, mode, timeout_ms } = {}) {
      return invokeHost("h.subagent_wait", { names, mode, timeout_ms });
    },
    session_logs: function session_logs(opts = {}) {
      const { limit, only_errors, keyword } = opts;
      return invokeHost("h.session_logs", { limit, only_errors, keyword });
    },
    evidence_slice: function evidence_slice(handleOrOpts, optsOrOffset, maybeLimit) {
      let payload;
      if (
        handleOrOpts &&
        typeof handleOrOpts === "object" &&
        !_Array_isArray(handleOrOpts) &&
        ("handle" in handleOrOpts || "ref" in handleOrOpts || !("blake3" in handleOrOpts))
      ) {
        payload = {};
        if (handleOrOpts.handle !== undefined) payload.handle = handleOrOpts.handle;
        if (handleOrOpts.ref !== undefined) payload.ref = handleOrOpts.ref;
        if (handleOrOpts.anchor !== undefined) payload.anchor = handleOrOpts.anchor;
        if (handleOrOpts.offset !== undefined) payload.offset = handleOrOpts.offset;
        if (handleOrOpts.limit !== undefined) payload.limit = handleOrOpts.limit;
      } else {
        payload = { handle: handleOrOpts };
        if (typeof optsOrOffset === "number") {
          payload.offset = optsOrOffset;
          if (maybeLimit !== undefined) payload.limit = maybeLimit;
        } else if (optsOrOffset && typeof optsOrOffset === "object") {
          if (optsOrOffset.anchor !== undefined) payload.anchor = optsOrOffset.anchor;
          if (optsOrOffset.offset !== undefined) payload.offset = optsOrOffset.offset;
          if (optsOrOffset.limit !== undefined) payload.limit = optsOrOffset.limit;
        }
      }
      return invokeHost("h.evidence_slice", payload);
    },
    verify_targets: function verify_targets(optsOrTargets, maybeTimeoutMs) {
      let payload;
      if (_Array_isArray(optsOrTargets)) {
        payload = { targets: optsOrTargets };
        if (maybeTimeoutMs !== undefined) payload.timeout_ms = maybeTimeoutMs;
      } else if (optsOrTargets && typeof optsOrTargets === "object") {
        payload = { ...optsOrTargets };
      } else {
        payload = { targets: optsOrTargets };
      }
      return invokeHost("h.verify_targets", payload);
    },
    patch_proof: function patch_proof(opts) {
      const payload = opts && typeof opts === "object" ? { ...opts } : {};
      return invokeHost("h.patch_proof", payload);
    },
    edit: function edit(filePathOrObj, edits, optsOrRev) {
      let payload;
      if (filePathOrObj && typeof filePathOrObj === "object" && !_Array_isArray(filePathOrObj)) {
        payload = {
          path: filePathOrObj.path,
          edits: filePathOrObj.edits,
          expected_rev: filePathOrObj.expected_rev,
          _object_overload: true,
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
    apply_patch: function apply_patch(patch) {
      return invokeHost("h.apply_patch", { patch });
    },
    makefun_deliver: function makefun_deliver(opts) {
      return invokeHost("h.makefun_deliver", opts && typeof opts === "object" ? opts : {});
    },
    bash: function bash(cmd, opts = {}) {
      const payload = { cmd };
      if (opts && typeof opts === "object") {
        if (opts.foreground_wait_ms !== undefined || (opts.background !== undefined && opts.background !== false)) {
          return _Promise.reject(makeCodedError("INVALID_ARGUMENT", "Nested h.bash cannot use background or foreground_wait_ms; omit both options and split longer work into shorter foreground calls"));
        }
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.timeout_ms !== undefined) payload.timeout_ms = opts.timeout_ms;
        if (opts.shell !== undefined) payload.shell = opts.shell;
        if (opts.pipefail !== undefined) payload.pipefail = opts.pipefail;
      }
      return invokeHost("h.bash", payload);
    },
    // The short form is a projection, not an alternative execution path.
    sh: async function sh(cmd, opts) {
      const r = await h.bash(cmd, opts);
      const result = { status: r.status, exit_code: r.exit_code ?? null, stdout: r.stdout, stderr: r.stderr };
      if (r.warnings) result.warnings = r.warnings;
      if (r.stdout_truncated || r.stderr_truncated) {
        result.stdout_truncated = r.stdout_truncated;
        result.stderr_truncated = r.stderr_truncated;
        if (r.evidence_handle) result.evidence_handle = r.evidence_handle;
      }
      return result;
    },
    daemon_start: function daemon_start(id, cmd, opts = {}) {
      const payload = { id, cmd };
      if (opts && typeof opts === "object") {
        if (opts.cwd !== undefined) payload.cwd = opts.cwd;
        if (opts.shell !== undefined) payload.shell = opts.shell;
        if (opts.max_log_lines !== undefined) payload.max_log_lines = opts.max_log_lines;
        if (opts.port !== undefined) payload.port = opts.port;
        if (opts.ready_timeout_ms !== undefined) payload.ready_timeout_ms = opts.ready_timeout_ms;
        if (opts.persist !== undefined) payload.persist = opts.persist;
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
    browser: function browser(steps) {
      return invokeHost("h.browser", { steps });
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


  function throwHostMappedError(info) {
    const msg = info && info.message ? info.message : "host operation failed";
    const name = info && info.name ? info.name : "Error";
    let err;
    if (name === "TypeError") err = new _TypeError(msg);
    else if (name === "RangeError") err = new _RangeError(msg);
    else if (name === "SyntaxError") err = new _SyntaxError(msg);
    else if (name === "ReferenceError") err = new _ReferenceError(msg);
    else if (name === "URIError") err = new _URIError(msg);
    else {
      err = new _Error(msg);
      err.name = name;
    }
    if (info && info.code !== undefined) {
      err.code = info.code;
    }
    throw err;
  }

  function unwrapBridgeJson(rawJson) {
    const parsed = _JSON_parse(rawJson);
    if (!parsed || !parsed.ok) {
      throwHostMappedError(parsed);
    }
    return parsed;
  }

  const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const B64_LOOKUP = new _Uint8Array(256);
  B64_LOOKUP.fill(255);
  for (let i = 0; i < B64_CHARS.length; i++) {
    B64_LOOKUP[B64_CHARS.charCodeAt(i)] = i;
  }

  function bytesToBase64(u8) {
    const len = u8.length;
    if (len === 0) return "";
    let out = "";
    let i = 0;
    for (; i + 2 < len; i += 3) {
      const n = (u8[i] << 16) | (u8[i + 1] << 8) | u8[i + 2];
      out +=
        B64_CHARS[(n >>> 18) & 63] +
        B64_CHARS[(n >>> 12) & 63] +
        B64_CHARS[(n >>> 6) & 63] +
        B64_CHARS[n & 63];
    }
    if (i < len) {
      const rem = len - i;
      if (rem === 1) {
        const n = u8[i];
        out += B64_CHARS[(n >>> 2) & 63] + B64_CHARS[(n << 4) & 63] + "==";
      } else {
        const n = (u8[i] << 8) | u8[i + 1];
        out +=
          B64_CHARS[(n >>> 10) & 63] +
          B64_CHARS[(n >>> 4) & 63] +
          B64_CHARS[(n << 2) & 63] +
          "=";
      }
    }
    return out;
  }

  function base64ToBytes(b64) {
    const len = b64.length;
    if (len === 0) return new _Uint8Array(0);
    let pad = 0;
    if (b64[len - 1] === "=") pad++;
    if (len > 1 && b64[len - 2] === "=") pad++;
    const outLen = ((len * 3) >> 2) - pad;
    const out = new _Uint8Array(outLen);
    let j = 0;
    for (let i = 0; i < len; i += 4) {
      const c0 = B64_LOOKUP[b64.charCodeAt(i)];
      const c1 = B64_LOOKUP[b64.charCodeAt(i + 1)];
      const c2 = B64_LOOKUP[b64.charCodeAt(i + 2)];
      const c3 = B64_LOOKUP[b64.charCodeAt(i + 3)];
      const n = (c0 << 18) | (c1 << 12) | ((c2 === 255 ? 0 : c2) << 6) | (c3 === 255 ? 0 : c3);
      out[j++] = (n >>> 16) & 0xff;
      if (j < outLen) out[j++] = (n >>> 8) & 0xff;
      if (j < outLen) out[j++] = n & 0xff;
    }
    return out;
  }

  function viewToBytes(viewOrBuf) {
    if (viewOrBuf instanceof _Uint8Array) {
      return viewOrBuf;
    }
    if (_ArrayBuffer.isView(viewOrBuf)) {
      return new _Uint8Array(viewOrBuf.buffer, viewOrBuf.byteOffset, viewOrBuf.byteLength);
    }
    if (viewOrBuf instanceof _ArrayBuffer || (_SharedArrayBuffer && viewOrBuf instanceof _SharedArrayBuffer)) {
      return new _Uint8Array(viewOrBuf);
    }
    throw new _TypeError("Expected ArrayBuffer or ArrayBufferView");
  }

  class GuestBuffer extends _Uint8Array {
    constructor(arg1, arg2, arg3) {
      if (typeof arg1 === "string") {
        const res = unwrapBridgeJson(bridge("bufFromString", arg1, arg2 === undefined ? "utf8" : _String(arg2)));
        const u8 = base64ToBytes(res.b64);
        super(u8.buffer, u8.byteOffset, u8.byteLength);
      } else if (arguments.length === 0) {
        super(0);
      } else if (arguments.length === 1) {
        super(arg1);
      } else if (arguments.length === 2) {
        super(arg1, arg2);
      } else {
        super(arg1, arg2, arg3);
      }
    }

    static isBuffer(obj) {
      return obj instanceof GuestBuffer;
    }

    static isEncoding(encoding) {
      return typeof encoding === "string" && _Boolean(bridge("bufIsEncoding", encoding));
    }

    static byteLength(value, encoding) {
      if (typeof value === "string") {
        const res = unwrapBridgeJson(bridge("bufByteLength", value, encoding === undefined ? "utf8" : _String(encoding)));
        return res.value;
      }
      if (_ArrayBuffer.isView(value) || value instanceof _ArrayBuffer || (_SharedArrayBuffer && value instanceof _SharedArrayBuffer)) {
        return value.byteLength;
      }
      throw new _TypeError('The "string" argument must be of type string or an instance of Buffer or ArrayBuffer');
    }

    static from(value, encodingOrOffset, length) {
      if (typeof value === "string") {
        const enc = encodingOrOffset === undefined ? "utf8" : _String(encodingOrOffset);
        const res = unwrapBridgeJson(bridge("bufFromString", value, enc));
        const u8 = base64ToBytes(res.b64);
        return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
      }
      if (value instanceof _ArrayBuffer || (_SharedArrayBuffer && value instanceof _SharedArrayBuffer)) {
        if (length !== undefined) {
          return new GuestBuffer(value, encodingOrOffset, length);
        }
        if (encodingOrOffset !== undefined) {
          return new GuestBuffer(value, encodingOrOffset);
        }
        return new GuestBuffer(value);
      }
      if (value instanceof _Uint8Array) {
        const copy = new _Uint8Array(value.length);
        copy.set(value);
        return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
      }
      if (_ArrayBuffer.isView(value)) {
        if (value instanceof _DataView) {
          return new GuestBuffer(0);
        }
        const copy = new _Uint8Array(value);
        return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
      }
      if (value && typeof value === "object" && value.type === "Buffer" && _Array_isArray(value.data)) {
        const copy = new _Uint8Array(value.data);
        return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
      }
      if (value !== null && typeof value === "object" && (typeof value.length === "number" || typeof value[_Symbol.iterator] === "function")) {
        const copy = _Uint8Array.from(value);
        return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
      }
      throw new _TypeError("The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array");
    }

    static alloc(size, fill, encoding) {
      const n = _Number(size);
      if (!_Number_isFinite(n) || n < 0) {
        throw new _RangeError('The value of "size" is out of range');
      }
      const buf = new GuestBuffer(_Math_trunc(n));
      if (fill !== undefined && buf.length > 0) {
        buf.fill(fill, 0, buf.length, encoding);
      }
      return buf;
    }

    static allocUnsafe(size) {
      return GuestBuffer.alloc(size);
    }

    static allocUnsafeSlow(size) {
      return GuestBuffer.alloc(size);
    }

    static concat(list, totalLength) {
      if (!_Array_isArray(list)) {
        throw new _TypeError('The "list" argument must be an instance of Array');
      }
      if (list.length === 0) return GuestBuffer.alloc(0);
      let len = 0;
      const views = [];
      for (let i = 0; i < list.length; i++) {
        const item = list[i];
        if (!(item instanceof _Uint8Array)) {
          throw new _TypeError('The "list[' + i + ']" argument must be an instance of Buffer or Uint8Array');
        }
        views.push(item);
        len += item.length;
      }
      if (totalLength !== undefined) {
        len = _Math_max(0, _Math_trunc(_Number(totalLength)));
      }
      const out = GuestBuffer.alloc(len);
      let offset = 0;
      for (let i = 0; i < views.length && offset < len; i++) {
        const item = views[i];
        const copyLen = _Math_min(item.length, len - offset);
        out.set(copyLen < item.length ? item.subarray(0, copyLen) : item, offset);
        offset += copyLen;
      }
      return out;
    }

    static compare(buf1, buf2) {
      if (!(buf1 instanceof _Uint8Array) || !(buf2 instanceof _Uint8Array)) {
        throw new _TypeError('The "buf1", "buf2" arguments must be an instance of Buffer or Uint8Array');
      }
      const minLen = _Math_min(buf1.length, buf2.length);
      for (let i = 0; i < minLen; i++) {
        if (buf1[i] !== buf2[i]) return buf1[i] < buf2[i] ? -1 : 1;
      }
      return buf1.length === buf2.length ? 0 : buf1.length < buf2.length ? -1 : 1;
    }

    toString(encoding = "utf8", start = 0, end = this.length) {
      const len = this.length;
      let s = start === undefined ? 0 : _Math_trunc(_Number(start));
      let e = end === undefined ? len : _Math_trunc(_Number(end));
      if (s < 0) s = _Math_max(0, len + s);
      if (e < 0) e = _Math_max(0, len + e);
      s = _Math_min(s, len);
      e = _Math_min(e, len);
      if (s >= e) return "";
      const b64 = bytesToBase64(this.subarray(s, e));
      const res = unwrapBridgeJson(bridge("bufToString", b64, encoding === undefined ? "utf8" : _String(encoding)));
      return res.value;
    }

    write(str, offset, length, encoding) {
      if (typeof str !== "string") {
        throw new _TypeError("Argument must be a string");
      }
      let off = 0;
      let maxLen = this.length;
      let enc = "utf8";
      if (typeof offset === "string") {
        enc = offset;
      } else if (offset !== undefined) {
        off = _Math_trunc(_Number(offset));
        if (typeof length === "string") {
          enc = length;
          maxLen = this.length - off;
        } else if (length !== undefined) {
          maxLen = _Math_trunc(_Number(length));
          if (encoding !== undefined) enc = _String(encoding);
        } else {
          maxLen = this.length - off;
        }
      }
      if (off < 0 || off > this.length) {
        throw new _RangeError("Attempt to write outside buffer bounds");
      }
      const avail = _Math_max(0, _Math_min(maxLen, this.length - off));
      if (avail === 0) return 0;
      const res = unwrapBridgeJson(bridge("bufWrite", str, avail, enc));
      if (res.written > 0) {
        const src = base64ToBytes(res.b64);
        this.set(src, off);
      }
      return res.written;
    }

    toJSON() {
      return { type: "Buffer", data: _Array.from(this) };
    }

    slice(start, end) {
      return this.subarray(start, end);
    }

    equals(other) {
      if (!(other instanceof _Uint8Array)) {
        throw new _TypeError('The "otherBuffer" argument must be an instance of Buffer or Uint8Array');
      }
      if (this.length !== other.length) return false;
      for (let i = 0; i < this.length; i++) {
        if (this[i] !== other[i]) return false;
      }
      return true;
    }

    compare(target, targetStart = 0, targetEnd = target?.length, sourceStart = 0, sourceEnd = this.length) {
      if (!(target instanceof _Uint8Array)) {
        throw new _TypeError('The "target" argument must be an instance of Buffer or Uint8Array');
      }
      const a = this.subarray(sourceStart, sourceEnd);
      const b = target.subarray(targetStart, targetEnd);
      return GuestBuffer.compare(a, b);
    }

    copy(target, targetStart = 0, sourceStart = 0, sourceEnd = this.length) {
      if (!(target instanceof _Uint8Array)) {
        throw new _TypeError('The "target" argument must be an instance of Buffer or Uint8Array');
      }
      const sStart = _Math_max(0, _Math_trunc(_Number(sourceStart)));
      const sEnd = _Math_min(this.length, _Math_trunc(_Number(sourceEnd)));
      const tStart = _Math_max(0, _Math_trunc(_Number(targetStart)));
      if (sStart >= sEnd || tStart >= target.length) return 0;
      const n = _Math_min(sEnd - sStart, target.length - tStart);
      target.set(this.subarray(sStart, sStart + n), tStart);
      return n;
    }

    fill(value, offset = 0, end = this.length, encoding = "utf8") {
      if (typeof offset === "string") {
        encoding = offset;
        offset = 0;
        end = this.length;
      } else if (typeof end === "string") {
        encoding = end;
        end = this.length;
      }
      const start = _Math_max(0, _Math_trunc(_Number(offset)));
      const stop = _Math_min(this.length, _Math_trunc(_Number(end)));
      if (start >= stop) return this;
      if (typeof value === "number") {
        super.fill(value & 0xff, start, stop);
        return this;
      }
      let pattern;
      if (typeof value === "string") {
        pattern = GuestBuffer.from(value, encoding);
      } else if (value instanceof _Uint8Array) {
        pattern = value;
      } else {
        super.fill(_Number(value) & 0xff, start, stop);
        return this;
      }
      if (pattern.length === 0) {
        super.fill(0, start, stop);
        return this;
      }
      if (pattern.length === 1) {
        super.fill(pattern[0], start, stop);
        return this;
      }
      for (let i = start; i < stop; i++) {
        this[i] = pattern[(i - start) % pattern.length];
      }
      return this;
    }

    indexOf(value, byteOffset = 0, encoding = "utf8") {
      if (typeof byteOffset === "string") {
        encoding = byteOffset;
        byteOffset = 0;
      }
      let start = _Math_trunc(_Number(byteOffset));
      if (start < 0) start = _Math_max(0, this.length + start);
      if (typeof value === "number") {
        return super.indexOf(value & 0xff, start);
      }
      const needle = typeof value === "string" ? GuestBuffer.from(value, encoding) : viewToBytes(value);
      if (needle.length === 0) return start <= this.length ? start : this.length;
      outer: for (let i = start; i <= this.length - needle.length; i++) {
        for (let j = 0; j < needle.length; j++) {
          if (this[i + j] !== needle[j]) continue outer;
        }
        return i;
      }
      return -1;
    }

    includes(value, byteOffset = 0, encoding = "utf8") {
      return this.indexOf(value, byteOffset, encoding) !== -1;
    }

    _dv() {
      return new _DataView(this.buffer, this.byteOffset, this.byteLength);
    }
    readUInt8(offset = 0) { return this._dv().getUint8(offset); }
    readUint8(offset = 0) { return this._dv().getUint8(offset); }
    readInt8(offset = 0) { return this._dv().getInt8(offset); }
    readUInt16BE(offset = 0) { return this._dv().getUint16(offset, false); }
    readUint16BE(offset = 0) { return this._dv().getUint16(offset, false); }
    readUInt16LE(offset = 0) { return this._dv().getUint16(offset, true); }
    readUint16LE(offset = 0) { return this._dv().getUint16(offset, true); }
    readInt16BE(offset = 0) { return this._dv().getInt16(offset, false); }
    readInt16LE(offset = 0) { return this._dv().getInt16(offset, true); }
    readUInt32BE(offset = 0) { return this._dv().getUint32(offset, false); }
    readUint32BE(offset = 0) { return this._dv().getUint32(offset, false); }
    readUInt32LE(offset = 0) { return this._dv().getUint32(offset, true); }
    readUint32LE(offset = 0) { return this._dv().getUint32(offset, true); }
    readInt32BE(offset = 0) { return this._dv().getInt32(offset, false); }
    readInt32LE(offset = 0) { return this._dv().getInt32(offset, true); }
    readFloatBE(offset = 0) { return this._dv().getFloat32(offset, false); }
    readFloatLE(offset = 0) { return this._dv().getFloat32(offset, true); }
    readDoubleBE(offset = 0) { return this._dv().getFloat64(offset, false); }
    readDoubleLE(offset = 0) { return this._dv().getFloat64(offset, true); }
    readBigUInt64BE(offset = 0) { return this._dv().getBigUint64(offset, false); }
    readBigUint64BE(offset = 0) { return this._dv().getBigUint64(offset, false); }
    readBigUInt64LE(offset = 0) { return this._dv().getBigUint64(offset, true); }
    readBigUint64LE(offset = 0) { return this._dv().getBigUint64(offset, true); }
    readBigInt64BE(offset = 0) { return this._dv().getBigInt64(offset, false); }
    readBigInt64LE(offset = 0) { return this._dv().getBigInt64(offset, true); }
    writeUInt8(value, offset = 0) { this._dv().setUint8(offset, value); return offset + 1; }
    writeUint8(value, offset = 0) { this._dv().setUint8(offset, value); return offset + 1; }
    writeInt8(value, offset = 0) { this._dv().setInt8(offset, value); return offset + 1; }
    writeUInt16BE(value, offset = 0) { this._dv().setUint16(offset, value, false); return offset + 2; }
    writeUint16BE(value, offset = 0) { this._dv().setUint16(offset, value, false); return offset + 2; }
    writeUInt16LE(value, offset = 0) { this._dv().setUint16(offset, value, true); return offset + 2; }
    writeUint16LE(value, offset = 0) { this._dv().setUint16(offset, value, true); return offset + 2; }
    writeInt16BE(value, offset = 0) { this._dv().setInt16(offset, value, false); return offset + 2; }
    writeInt16LE(value, offset = 0) { this._dv().setInt16(offset, value, true); return offset + 2; }
    writeUInt32BE(value, offset = 0) { this._dv().setUint32(offset, value, false); return offset + 4; }
    writeUint32BE(value, offset = 0) { this._dv().setUint32(offset, value, false); return offset + 4; }
    writeUInt32LE(value, offset = 0) { this._dv().setUint32(offset, value, true); return offset + 4; }
    writeUint32LE(value, offset = 0) { this._dv().setUint32(offset, value, true); return offset + 4; }
    writeInt32BE(value, offset = 0) { this._dv().setInt32(offset, value, false); return offset + 4; }
    writeInt32LE(value, offset = 0) { this._dv().setInt32(offset, value, true); return offset + 4; }
    writeFloatBE(value, offset = 0) { this._dv().setFloat32(offset, value, false); return offset + 4; }
    writeFloatLE(value, offset = 0) { this._dv().setFloat32(offset, value, true); return offset + 4; }
    writeDoubleBE(value, offset = 0) { this._dv().setFloat64(offset, value, false); return offset + 8; }
    writeDoubleLE(value, offset = 0) { this._dv().setFloat64(offset, value, true); return offset + 8; }
    writeBigUInt64BE(value, offset = 0) { this._dv().setBigUint64(offset, value, false); return offset + 8; }
    writeBigUint64BE(value, offset = 0) { this._dv().setBigUint64(offset, value, false); return offset + 8; }
    writeBigUInt64LE(value, offset = 0) { this._dv().setBigUint64(offset, value, true); return offset + 8; }
    writeBigUint64LE(value, offset = 0) { this._dv().setBigUint64(offset, value, true); return offset + 8; }
    writeBigInt64BE(value, offset = 0) { this._dv().setBigInt64(offset, value, false); return offset + 8; }
    writeBigInt64LE(value, offset = 0) { this._dv().setBigInt64(offset, value, true); return offset + 8; }
  }

  function makePathNamespace(ns, info) {
    function call(method, args) {
      const res = unwrapBridgeJson(bridge("pathCall", ns, method, _JSON_stringify(args)));
      return res.value;
    }
    const obj = {
      sep: info.sep,
      delimiter: info.delimiter,
      basename: function basename(p, suffix) { return call("basename", suffix === undefined ? [p] : [p, suffix]); },
      dirname: function dirname(p) { return call("dirname", [p]); },
      extname: function extname(p) { return call("extname", [p]); },
      format: function format(pathObj) { return call("format", [pathObj]); },
      isAbsolute: function isAbsolute(p) { return call("isAbsolute", [p]); },
      join: function join(...paths) { return call("join", paths); },
      normalize: function normalize(p) { return call("normalize", [p]); },
      parse: function parse(p) { return call("parse", [p]); },
      relative: function relative(from, to) { return call("relative", [from, to]); },
      resolve: function resolve(...paths) { return call("resolve", paths); },
      toNamespacedPath: function toNamespacedPath(p) { return call("toNamespacedPath", [p]); },
    };
    if (info.hasMatchesGlob) {
      obj.matchesGlob = function matchesGlob(p, pattern) { return call("matchesGlob", [p, pattern]); };
    }
    return obj;
  }

  const pathMeta = _JSON_parse(bridge("pathInfo"));
  const guestPathPosix = makePathNamespace("posix", pathMeta.posix);
  const guestPathWin32 = makePathNamespace("win32", pathMeta.win32);
  guestPathPosix.posix = guestPathPosix;
  guestPathPosix.win32 = guestPathWin32;
  guestPathWin32.posix = guestPathPosix;
  guestPathWin32.win32 = guestPathWin32;
  const guestPath = makePathNamespace("default", pathMeta);
  guestPath.posix = guestPathPosix;
  guestPath.win32 = guestPathWin32;

  const USP_INTERNAL = _Symbol("uspInternal");
  class GuestURLSearchParams {
    constructor(init, internalToken) {
      if (init === USP_INTERNAL) {
        this._id = internalToken;
        return;
      }
      let kind = "empty";
      let payload = null;
      if (init !== undefined) {
        if (init instanceof GuestURLSearchParams) {
          kind = "string";
          payload = init.toString();
        } else if (typeof init === "string") {
          kind = "string";
          payload = init;
        } else if (_Array_isArray(init) || (init && typeof init === "object" && typeof init[_Symbol.iterator] === "function")) {
          kind = "entries";
          payload = _Array.from(init, (pair) => {
            if (!_Array_isArray(pair) && (!pair || typeof pair[_Symbol.iterator] !== "function")) {
              throw new _TypeError("Failed to construct 'URLSearchParams': Each pair must be iterable");
            }
            const arr = _Array.from(pair);
            if (arr.length !== 2) {
              throw new _TypeError("Failed to construct 'URLSearchParams': Each pair must have 2 elements");
            }
            return [_String(arr[0]), _String(arr[1])];
          });
        } else if (init && typeof init === "object") {
          kind = "record";
          const rec = {};
          const keys = _Object_keys(init);
          for (let i = 0; i < keys.length; i++) {
            rec[keys[i]] = _String(init[keys[i]]);
          }
          payload = rec;
        } else {
          kind = "string";
          payload = _String(init);
        }
      }
      const res = unwrapBridgeJson(bridge("uspNew", kind, payload === null ? "" : _JSON_stringify(payload)));
      this._id = res.id;
    }

    get size() {
      return unwrapBridgeJson(bridge("uspOp", this._id, "__size__", "[]")).value;
    }
    append(name, value) {
      unwrapBridgeJson(bridge("uspOp", this._id, "append", _JSON_stringify([_String(name), _String(value)])));
    }
    delete(name, value) {
      const args = value === undefined ? [_String(name)] : [_String(name), _String(value)];
      unwrapBridgeJson(bridge("uspOp", this._id, "delete", _JSON_stringify(args)));
    }
    get(name) {
      return unwrapBridgeJson(bridge("uspOp", this._id, "get", _JSON_stringify([_String(name)]))).value;
    }
    getAll(name) {
      return unwrapBridgeJson(bridge("uspOp", this._id, "getAll", _JSON_stringify([_String(name)]))).value;
    }
    has(name, value) {
      const args = value === undefined ? [_String(name)] : [_String(name), _String(value)];
      return unwrapBridgeJson(bridge("uspOp", this._id, "has", _JSON_stringify(args))).value;
    }
    set(name, value) {
      unwrapBridgeJson(bridge("uspOp", this._id, "set", _JSON_stringify([_String(name), _String(value)])));
    }
    sort() {
      unwrapBridgeJson(bridge("uspOp", this._id, "sort", "[]"));
    }
    toString() {
      return unwrapBridgeJson(bridge("uspOp", this._id, "toString", "[]")).value;
    }
    *entries() {
      const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
      for (let i = 0; i < list.length; i++) {
        yield [list[i][0], list[i][1]];
      }
    }
    *keys() {
      const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
      for (let i = 0; i < list.length; i++) {
        yield list[i][0];
      }
    }
    *values() {
      const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
      for (let i = 0; i < list.length; i++) {
        yield list[i][1];
      }
    }
    forEach(callback, thisArg) {
      if (typeof callback !== "function") {
        throw new _TypeError("callback must be a function");
      }
      const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
      for (let i = 0; i < list.length; i++) {
        callback.call(thisArg, list[i][1], list[i][0], this);
      }
    }
    [_Symbol.iterator]() {
      return this.entries();
    }
  }

  class GuestURL {
    constructor(input, base) {
      if (input === USP_INTERNAL) {
        this._id = base.urlId;
        this._searchParams = new GuestURLSearchParams(USP_INTERNAL, base.uspId);
        return;
      }
      const hasBase = base !== undefined;
      const res = unwrapBridgeJson(bridge("urlNew", _String(input), hasBase, hasBase ? _String(base) : ""));
      this._id = res.urlId;
      this._searchParams = new GuestURLSearchParams(USP_INTERNAL, res.uspId);
    }

    static canParse(input, base) {
      const hasBase = base !== undefined;
      return _Boolean(bridge("urlCanParse", _String(input), hasBase, hasBase ? _String(base) : ""));
    }

    static parse(input, base) {
      const hasBase = base !== undefined;
      const res = unwrapBridgeJson(bridge("urlParse", _String(input), hasBase, hasBase ? _String(base) : ""));
      if (!res.found) return null;
      return new GuestURL(USP_INTERNAL, res);
    }

    get href() { return unwrapBridgeJson(bridge("urlProp", this._id, "href", false, "")).value; }
    set href(v) { unwrapBridgeJson(bridge("urlProp", this._id, "href", true, _String(v))); }
    get origin() { return unwrapBridgeJson(bridge("urlProp", this._id, "origin", false, "")).value; }
    get protocol() { return unwrapBridgeJson(bridge("urlProp", this._id, "protocol", false, "")).value; }
    set protocol(v) { unwrapBridgeJson(bridge("urlProp", this._id, "protocol", true, _String(v))); }
    get username() { return unwrapBridgeJson(bridge("urlProp", this._id, "username", false, "")).value; }
    set username(v) { unwrapBridgeJson(bridge("urlProp", this._id, "username", true, _String(v))); }
    get password() { return unwrapBridgeJson(bridge("urlProp", this._id, "password", false, "")).value; }
    set password(v) { unwrapBridgeJson(bridge("urlProp", this._id, "password", true, _String(v))); }
    get host() { return unwrapBridgeJson(bridge("urlProp", this._id, "host", false, "")).value; }
    set host(v) { unwrapBridgeJson(bridge("urlProp", this._id, "host", true, _String(v))); }
    get hostname() { return unwrapBridgeJson(bridge("urlProp", this._id, "hostname", false, "")).value; }
    set hostname(v) { unwrapBridgeJson(bridge("urlProp", this._id, "hostname", true, _String(v))); }
    get port() { return unwrapBridgeJson(bridge("urlProp", this._id, "port", false, "")).value; }
    set port(v) { unwrapBridgeJson(bridge("urlProp", this._id, "port", true, _String(v))); }
    get pathname() { return unwrapBridgeJson(bridge("urlProp", this._id, "pathname", false, "")).value; }
    set pathname(v) { unwrapBridgeJson(bridge("urlProp", this._id, "pathname", true, _String(v))); }
    get search() { return unwrapBridgeJson(bridge("urlProp", this._id, "search", false, "")).value; }
    set search(v) { unwrapBridgeJson(bridge("urlProp", this._id, "search", true, _String(v))); }
    get hash() { return unwrapBridgeJson(bridge("urlProp", this._id, "hash", false, "")).value; }
    set hash(v) { unwrapBridgeJson(bridge("urlProp", this._id, "hash", true, _String(v))); }
    get searchParams() { return this._searchParams; }
    toString() { return this.href; }
    toJSON() { return this.href; }
  }

  class GuestTextEncoder {
    get encoding() {
      return "utf-8";
    }
    encode(input = "") {
      const b64 = bridge("textEncode", _String(input));
      return base64ToBytes(b64);
    }
    encodeInto(source, destination) {
      if (!(destination instanceof _Uint8Array)) {
        throw new _TypeError('The "destination" argument must be an instance of Uint8Array');
      }
      const res = _JSON_parse(bridge("textEncodeInto", _String(source), destination.length));
      const bytes = base64ToBytes(res.b64);
      destination.set(bytes, 0);
      return { read: res.read, written: res.written };
    }
  }

  class GuestTextDecoder {
    constructor(label = "utf-8", options = {}) {
      const opts = options && typeof options === "object"
        ? { fatal: _Boolean(options.fatal), ignoreBOM: _Boolean(options.ignoreBOM) }
        : {};
      const res = unwrapBridgeJson(bridge("textDecoderNew", _String(label), _JSON_stringify(opts)));
      this._id = res.id;
      this._encoding = res.encoding;
      this._fatal = res.fatal;
      this._ignoreBOM = res.ignoreBOM;
    }
    get encoding() { return this._encoding; }
    get fatal() { return this._fatal; }
    get ignoreBOM() { return this._ignoreBOM; }
    decode(input, options) {
      let b64 = "";
      if (input !== undefined) {
        b64 = bytesToBase64(viewToBytes(input));
      }
      const stream = _Boolean(options && typeof options === "object" && options.stream);
      const res = unwrapBridgeJson(bridge("textDecoderDecode", this._id, b64, stream));
      return res.value;
    }
  }

  function guestAtob(data) {
    if (arguments.length === 0) {
      throw new _TypeError("Failed to execute 'atob': 1 argument required, but only 0 present.");
    }
    return unwrapBridgeJson(bridge("atob", _String(data))).value;
  }

  function guestBtoa(data) {
    if (arguments.length === 0) {
      throw new _TypeError("Failed to execute 'btoa': 1 argument required, but only 0 present.");
    }
    return unwrapBridgeJson(bridge("btoa", _String(data))).value;
  }

  function makeDataCloneError(message) {
    const err = new _Error(message || "Value could not be cloned");
    err.name = "DataCloneError";
    err.code = 25;
    return err;
  }

  function guestStructuredClone(value, options) {
    if (options !== undefined && options !== null && typeof options !== "object") {
      throw new _TypeError('The "options" argument must be of type object');
    }
    const transferSet = new _Set();
    if (options && options.transfer !== undefined) {
      const tr = options.transfer;
      if (!tr || typeof tr[_Symbol.iterator] !== "function") {
        throw new _TypeError("transfer option must be iterable");
      }
      for (const item of tr) {
        if (!(item instanceof _ArrayBuffer)) {
          throw makeDataCloneError("Found invalid value in transferList.");
        }
        if (item.detached) {
          throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
        }
        if (transferSet.has(item)) {
          throw makeDataCloneError("Transfer list contains duplicate ArrayBuffer");
        }
        if (typeof item.transfer !== "function") {
          throw makeDataCloneError("ArrayBuffer transfer is not supported");
        }
        transferSet.add(item);
      }
    }

    const seen = new _Map();
    function clone(val) {
      if (val === null || val === undefined) return val;
      const t = typeof val;
      if (t === "boolean" || t === "number" || t === "string" || t === "bigint") {
        return val;
      }
      if (t === "function" || t === "symbol") {
        throw makeDataCloneError("Value could not be cloned");
      }
      if (seen.has(val)) return seen.get(val);
      if (
        val instanceof _Promise ||
        val instanceof _WeakMap ||
        val instanceof _WeakSet ||
        (_WeakRef && val instanceof _WeakRef) ||
        (_FinalizationRegistry && val instanceof _FinalizationRegistry) ||
        val instanceof GuestURL ||
        val instanceof GuestURLSearchParams ||
        val instanceof GuestHash ||
        val instanceof GuestHmac ||
        val instanceof GuestTextEncoder ||
        val instanceof GuestTextDecoder ||
        val instanceof GuestAbortController ||
        val instanceof GuestAbortSignal
      ) {
        throw makeDataCloneError("Value could not be cloned");
      }
      if (val instanceof _Date) {
        const d = new _Date(val.getTime());
        seen.set(val, d);
        return d;
      }
      if (val instanceof _RegExp) {
        const r = new _RegExp(val.source, val.flags);
        seen.set(val, r);
        return r;
      }
      if (val instanceof _Error) {
        let e;
        if (val instanceof _TypeError) e = new _TypeError(val.message);
        else if (val instanceof _RangeError) e = new _RangeError(val.message);
        else if (val instanceof _SyntaxError) e = new _SyntaxError(val.message);
        else if (val instanceof _ReferenceError) e = new _ReferenceError(val.message);
        else if (val instanceof _URIError) e = new _URIError(val.message);
        else if (val instanceof _EvalError) e = new _EvalError(val.message);
        else e = new _Error(val.message);
        e.name = val.name;
        seen.set(val, e);
        return e;
      }
      if (val instanceof _ArrayBuffer) {
        if (val.detached) {
          throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
        }
        const ab = val.slice(0);
        seen.set(val, ab);
        return ab;
      }
      if (_SharedArrayBuffer && val instanceof _SharedArrayBuffer) {
        seen.set(val, val);
        return val;
      }
      if (_ArrayBuffer.isView(val)) {
        if (val.buffer && val.buffer.detached) {
          throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
        }
        const clonedBuf = clone(val.buffer);
        let view;
        if (val instanceof GuestBuffer) {
          view = new GuestBuffer(clonedBuf, val.byteOffset, val.byteLength);
        } else if (val instanceof _DataView) {
          view = new _DataView(clonedBuf, val.byteOffset, val.byteLength);
        } else if (val instanceof _Uint8Array) {
          view = new _Uint8Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Int8Array) {
          view = new _Int8Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Uint8ClampedArray) {
          view = new _Uint8ClampedArray(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Int16Array) {
          view = new _Int16Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Uint16Array) {
          view = new _Uint16Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Int32Array) {
          view = new _Int32Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Uint32Array) {
          view = new _Uint32Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Float32Array) {
          view = new _Float32Array(clonedBuf, val.byteOffset, val.length);
        } else if (val instanceof _Float64Array) {
          view = new _Float64Array(clonedBuf, val.byteOffset, val.length);
        } else if (_BigInt64Array && val instanceof _BigInt64Array) {
          view = new _BigInt64Array(clonedBuf, val.byteOffset, val.length);
        } else if (_BigUint64Array && val instanceof _BigUint64Array) {
          view = new _BigUint64Array(clonedBuf, val.byteOffset, val.length);
        } else {
          view = new _Uint8Array(clonedBuf, val.byteOffset, val.byteLength);
        }
        seen.set(val, view);
        return view;
      }
      if (val instanceof _Map) {
        const m = new _Map();
        seen.set(val, m);
        val.forEach((v, k) => m.set(clone(k), clone(v)));
        return m;
      }
      if (val instanceof _Set) {
        const s = new _Set();
        seen.set(val, s);
        val.forEach((v) => s.add(clone(v)));
        return s;
      }
      if (_Array_isArray(val)) {
        const arr = new _Array(val.length);
        seen.set(val, arr);
        for (let i = 0; i < val.length; i++) {
          if (i in val) arr[i] = clone(val[i]);
        }
        return arr;
      }
      const proto = _Object_getPrototypeOf(val);
      const out = proto === null ? _Object.create(null) : {};
      seen.set(val, out);
      const keys = _Object_keys(val);
      for (let i = 0; i < keys.length; i++) {
        out[keys[i]] = clone(val[keys[i]]);
      }
      return out;
    }

    const result = clone(value);
    for (const ab of transferSet) {
      if (!ab.detached) {
        ab.transfer();
      }
    }
    return result;
  }

  class GuestHash {
    constructor(id) {
      this._id = id;
    }
    update(data, inputEncoding) {
      let isB64 = false;
      let payload;
      if (typeof data === "string") {
        payload = data;
      } else if (_ArrayBuffer.isView(data) || data instanceof _ArrayBuffer || (_SharedArrayBuffer && data instanceof _SharedArrayBuffer)) {
        isB64 = true;
        payload = bytesToBase64(viewToBytes(data));
      } else {
        throw new _TypeError('The "data" argument must be of type string or an instance of Buffer, TypedArray, or DataView');
      }
      unwrapBridgeJson(bridge("cryptoOp", "update", this._id, payload, _JSON_stringify({ isB64, enc: inputEncoding })));
      return this;
    }
    digest(encoding) {
      const res = unwrapBridgeJson(bridge("cryptoOp", "digest", this._id, encoding === undefined ? undefined : _String(encoding)));
      if (res.isB64) {
        const u8 = base64ToBytes(res.value);
        return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
      }
      return res.value;
    }
    copy() {
      const res = unwrapBridgeJson(bridge("cryptoOp", "copy", this._id));
      return new GuestHash(res.id);
    }
  }

  class GuestHmac {
    constructor(id) {
      this._id = id;
    }
    update(data, inputEncoding) {
      let isB64 = false;
      let payload;
      if (typeof data === "string") {
        payload = data;
      } else if (_ArrayBuffer.isView(data) || data instanceof _ArrayBuffer || (_SharedArrayBuffer && data instanceof _SharedArrayBuffer)) {
        isB64 = true;
        payload = bytesToBase64(viewToBytes(data));
      } else {
        throw new _TypeError('The "data" argument must be of type string or an instance of Buffer, TypedArray, or DataView');
      }
      unwrapBridgeJson(bridge("cryptoOp", "update", this._id, payload, _JSON_stringify({ isB64, enc: inputEncoding })));
      return this;
    }
    digest(encoding) {
      const res = unwrapBridgeJson(bridge("cryptoOp", "digest", this._id, encoding === undefined ? undefined : _String(encoding)));
      if (res.isB64) {
        const u8 = base64ToBytes(res.value);
        return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
      }
      return res.value;
    }
  }

  const guestCrypto = {
    createHash: function createHash(algorithm) {
      const res = unwrapBridgeJson(bridge("cryptoOp", "createHash", _String(algorithm)));
      return new GuestHash(res.id);
    },
    createHmac: function createHmac(algorithm, key) {
      let isB64 = false;
      let keyVal;
      if (typeof key === "string") {
        keyVal = key;
      } else if (_ArrayBuffer.isView(key) || key instanceof _ArrayBuffer || (_SharedArrayBuffer && key instanceof _SharedArrayBuffer)) {
        isB64 = true;
        keyVal = bytesToBase64(viewToBytes(key));
      } else {
        throw new _TypeError('The "key" argument must be of type string or an instance of Buffer, TypedArray, or DataView');
      }
      const res = unwrapBridgeJson(bridge("cryptoOp", "createHmac", _String(algorithm), keyVal, isB64));
      return new GuestHmac(res.id);
    },
    randomUUID: function randomUUID() {
      return unwrapBridgeJson(bridge("cryptoOp", "randomUUID")).value;
    },
    randomBytes: function randomBytes(size) {
      const res = unwrapBridgeJson(bridge("cryptoOp", "randomBytes", _Number(size)));
      const u8 = base64ToBytes(res.b64);
      return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
    },
    randomInt: function randomInt(min, max) {
      const hasMax = max !== undefined;
      return unwrapBridgeJson(bridge("cryptoOp", "randomInt", _Number(min), hasMax, hasMax ? _Number(max) : 0)).value;
    },
    timingSafeEqual: function timingSafeEqual(a, b) {
      const b64A = bytesToBase64(viewToBytes(a));
      const b64B = bytesToBase64(viewToBytes(b));
      return unwrapBridgeJson(bridge("cryptoOp", "timingSafeEqual", b64A, b64B)).value;
    },
    getHashes: function getHashes() {
      return unwrapBridgeJson(bridge("cryptoOp", "getHashes")).value;
    },
    getRandomValues: function getRandomValues(typedArray) {
      const isIntTypedArray =
        typedArray instanceof _Int8Array ||
        typedArray instanceof _Uint8Array ||
        typedArray instanceof _Uint8ClampedArray ||
        typedArray instanceof _Int16Array ||
        typedArray instanceof _Uint16Array ||
        typedArray instanceof _Int32Array ||
        typedArray instanceof _Uint32Array ||
        (_BigInt64Array && typedArray instanceof _BigInt64Array) ||
        (_BigUint64Array && typedArray instanceof _BigUint64Array);
      if (!isIntTypedArray) {
        const err = new _Error("The data argument must be an integer-type TypedArray");
        err.name = "TypeMismatchError";
        throw err;
      }
      if (typedArray.byteLength > 65536) {
        const err = new _Error("The requested length exceeds 65,536 bytes");
        err.name = "QuotaExceededError";
        err.code = 22;
        throw err;
      }
      if (typedArray.byteLength > 0) {
        const res = unwrapBridgeJson(bridge("cryptoOp", "randomBytes", typedArray.byteLength));
        const bytes = base64ToBytes(res.b64);
        new _Uint8Array(typedArray.buffer, typedArray.byteOffset, typedArray.byteLength).set(bytes);
      }
      return typedArray;
    },
    subtle: (function () {
      const SUBTLE_ALGS = {
        "SHA-1": "sha1",
        "SHA-256": "sha256",
        "SHA-384": "sha384",
        "SHA-512": "sha512",
      };
      function subtleUnsupported(method) {
        const err = makeCodedError(
          "CAPABILITY_UNSUPPORTED",
          "CAPABILITY_UNSUPPORTED: crypto.subtle." + method + " is not supported in run_code sandbox",
          _JSON_stringify({ method: "crypto.subtle." + method })
        );
        err.name = "NotSupportedError";
        return _Promise.reject(err);
      }
      return {
        digest: function digest(algorithm, data) {
          return new _Promise((resolve, reject) => {
            try {
              const rawAlg =
                typeof algorithm === "string"
                  ? algorithm
                  : algorithm && typeof algorithm === "object" && typeof algorithm.name === "string"
                    ? algorithm.name
                    : null;
              if (!rawAlg) {
                throw new _TypeError("Invalid algorithm argument");
              }
              const nodeAlg = SUBTLE_ALGS[rawAlg.toUpperCase()];
              if (!nodeAlg) {
                const err = new _Error("Unrecognized or unsupported digest algorithm: " + rawAlg);
                err.name = "NotSupportedError";
                throw err;
              }
              const bytes = viewToBytes(data);
              const b64 = bytesToBase64(bytes);
              const res = unwrapBridgeJson(bridge("cryptoOp", "subtleDigest", nodeAlg, b64));
              const out = base64ToBytes(res.b64);
              resolve(out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength));
            } catch (err) {
              reject(err);
            }
          });
        },
        encrypt: function encrypt() { return subtleUnsupported("encrypt"); },
        decrypt: function decrypt() { return subtleUnsupported("decrypt"); },
        sign: function sign() { return subtleUnsupported("sign"); },
        verify: function verify() { return subtleUnsupported("verify"); },
        generateKey: function generateKey() { return subtleUnsupported("generateKey"); },
        deriveKey: function deriveKey() { return subtleUnsupported("deriveKey"); },
        deriveBits: function deriveBits() { return subtleUnsupported("deriveBits"); },
        importKey: function importKey() { return subtleUnsupported("importKey"); },
        exportKey: function exportKey() { return subtleUnsupported("exportKey"); },
        wrapKey: function wrapKey() { return subtleUnsupported("wrapKey"); },
        unwrapKey: function unwrapKey() { return subtleUnsupported("unwrapKey"); },
      };
    })(),
  };

  globalThis.AbortSignal = GuestAbortSignal;
  globalThis.AbortController = GuestAbortController;
  globalThis.Buffer = GuestBuffer;
  globalThis.path = guestPath;
  globalThis.crypto = guestCrypto;
  globalThis.URL = GuestURL;
  globalThis.URLSearchParams = GuestURLSearchParams;
  globalThis.TextEncoder = GuestTextEncoder;
  globalThis.TextDecoder = GuestTextDecoder;
  globalThis.structuredClone = guestStructuredClone;
  globalThis.atob = guestAtob;
  globalThis.btoa = guestBtoa;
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

const SANDBOX_BOOTSTRAP_SCRIPT = new vm.Script(SANDBOX_BOOTSTRAP, {
  filename: "run_code_bootstrap.mjs",
});

function serializeHostError(err) {
  return JSON.stringify({
    ok: false,
    name: err?.name || "Error",
    code: err?.code,
    message: err?.message || String(err),
  });
}

function buildSandbox(state) {
  function hostBridge(op, a, b, c, d) {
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
        const level = typeof a === "string" ? a : "log";
        if (state.logs.length >= MAX_LOG_LINES || state.logChars >= MAX_LOG_CHARS) {
          state.droppedLogCalls += 1;
          if (level === "error") state.droppedErrorCalls += 1;
          return false;
        }
        const text = typeof b === "string" ? b : String(b ?? "");
        const line = level === "log" ? text : `[${level}] ${text}`;
        state.logs.push(line);
        if (state.liveLogs) writeMsg({ type: "exec_log", call_id: state.callId, text: line.slice(0, 2048) });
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
            const digest = crypto.createHash(b).update(Buffer.from(c || "", "base64")).digest();
            return JSON.stringify({ ok: true, b64: digest.toString("base64") });
          }
          throw new TypeError("Unknown crypto operation: " + String(a));
        } catch (err) {
          return serializeHostError(err);
        }
      }

      case "registerToolResult": {
        if (
          state.active &&
          !state.revoked &&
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

      case "omitToolKeys": {
        if (a !== null && typeof a === "object") {
          const tool = state.toolResultViews.get(a);
          if (tool) {
            return getOmittedToolKeysKind(tool, a);
          }
        }
        return 0;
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
    liveLogs: msg.live_logs === true,
    active: true,
    draining: false,
    revoked: false,
    revokedLateTimers: 0,
    revokedLateIpc: 0,
    logs: [],
    logChars: 0,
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
    const extraLogTruncation =
      state.droppedLogCalls > 0
        ? {
            logs_truncated: true,
            dropped_log_calls: state.droppedLogCalls,
            dropped_error_calls: state.droppedErrorCalls,
          }
        : {};

    if (ok) {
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
          ...extraLogTruncation,
        });
        return;
      }
      const MAX_RETURN_BYTES = 256 * 1024;
      const size = projectedJson === undefined ? 0 : Buffer.byteLength(projectedJson, "utf8");
      const projectedValue = size > MAX_RETURN_BYTES
        ? { truncated: true, original_bytes: size, max_return_bytes: MAX_RETURN_BYTES,
            note: "run_code return value exceeded the JSON byte limit; return a smaller summary" }
        : projectedJson === undefined ? null : JSON.parse(projectedJson);
      writeMsg({
        type: "exec_result",
        call_id: callId,
        ok: true,
        value: projectedValue,
        logs: state.logs,
        duration_ms: durationMs,
        revoked_late_timers: state.revokedLateTimers,
        ...extraDrained,
        ...extraLogTruncation,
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
        ...extraLogTruncation,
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
    let message = typeof errObj.message === "string" ? errObj.message : "tool call failed";
    // Only the gateway's regex parser can trigger this hint. Never retry the search
    // as a literal: that could turn a rejected pattern into a false zero-hit result.
    if (pending.tool === "h.grep" && code === "INVALID_ARGUMENT" &&
        message.startsWith("invalid regex pattern '") && message.includes("': regex parse error:")) {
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
