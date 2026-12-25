// One run of a script: its state, and what it keeps on the host.
import { parentPort } from "node:worker_threads";
import { SCRIPT_NAME } from "./errors.mjs";

export function sendToParent(message) {
  parentPort?.postMessage(message);
}

export function createCall(callId, code) {
  return {
    callId,
    startNs: process.hrtime.bigint(),
    // The line after the script, on which the wrapper calls it.
    wrapperEnd: `${SCRIPT_NAME}:${code.split("\n").length + 1}:`,
    /** Ends the call when its time is up. */
    timer: null,

    // active -> draining (the script has returned, its tool calls have not) -> revoked
    active: true,
    draining: false,
    revoked: false,
    settled: false,
    running: false,
    flushed: false,
    drainTarget: null,

    logs: [],
    logChars: 0,
    logsTruncated: false,
    droppedLogCalls: 0,
    droppedErrorCalls: 0,
    warnings: [],

    timers: new Map(),
    timerSeq: 0,
    revokedLateTimers: 0,
    pendingRpc: new Map(),
    lateCalls: [],
    toolResultViews: new WeakMap(),
    guestAbortCb: null,
    promiseProto: null,
    unhandled: new Map(),

    // Objects of the host behind handles of the script.
    handleSeq: 0,
    cryptoObjs: new Map(),
    urls: new Map(),
    urlSearchParams: new Map(),
    textDecoders: new Map(),
  };
}

/** Whether the script may still change something. */
export function isCallMutable(state) {
  return state.active && !state.revoked && !state.draining;
}

export function requireMutable(state) {
  if (!isCallMutable(state)) {
    throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
  }
}

/** Keeps an object for the script and returns its handle. */
export function hold(state, objects, object) {
  const id = ++state.handleSeq;
  objects.set(id, object);
  return id;
}

export function held(objects, id, name) {
  const object = objects.get(id);
  if (!object) throw new TypeError(`Invalid ${name} handle`);
  return object;
}
