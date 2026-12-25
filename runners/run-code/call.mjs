// One run of a script: its state, and what it keeps on the host.
import { parentPort } from "node:worker_threads";
import { SCRIPT_NAME } from "./errors.mjs";

export function sendToParent(message) {
  parentPort.postMessage(message);
}

export function createCall(callId, code) {
  return {
    callId,
    startNs: process.hrtime.bigint(),
    // The line after the script, on which the wrapper calls it.
    wrapperEnd: `${SCRIPT_NAME}:${code.split("\n").length + 1}:`,
    /** Ends the call when its time is up. */
    timer: null,

    // running -> draining (the script has returned, its tool calls have not) -> ended
    phase: "running",
    /** The script may still loop in this worker. */
    isLoose: false,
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
    promiseProto: null,
    unhandled: new Map(),

    /** Objects of the host by the handles that the script has of them. */
    held: new Map(),
  };
}

/** Whether the script may still change something. */
export function isCallMutable(state) {
  return state.phase === "running";
}

export function requireMutable(state) {
  if (!isCallMutable(state)) {
    throw Object.assign(new Error("call is draining or ended"), { code: "CALL_REVOKED" });
  }
}

/** Calls back into the sandbox. An error in there must not end the warm worker. */
export function callGuest(callback, ...args) {
  try {
    callback(...args);
  } catch {}
}

/** Keeps an object for the script and returns its handle. */
export function hold(state, object) {
  const id = state.held.size + 1;
  state.held.set(id, object);
  return id;
}

export const held = (state, id) => state.held.get(id);
