// Timers of the script. The host keeps them, so that none outlives its call.
import { isCallMutable } from "../call.mjs";

const STOP = { timeout: clearTimeout, interval: clearInterval, immediate: clearImmediate };

const delayOf = (ms) => (typeof ms === "number" && Number.isFinite(ms) ? ms : 0);

/** Whether the script may still go on. One that comes too late is counted. */
function inTime(state) {
  if (isCallMutable(state)) return true;
  state.revokedLateTimers += 1;
  return false;
}

/** Calls back into the script. An error in there must not end the warm worker. */
function run(fn) {
  try {
    fn?.();
  } catch {}
}

function start(state, kind, fn, arm) {
  if (!inTime(state)) return 0;
  const id = ++state.timerSeq;
  const handle = arm(() => {
    if (kind !== "interval") state.timers.delete(id);
    if (inTime(state)) run(fn);
    else stop(state, kind, id);
  });
  state.timers.set(id, { kind, handle });
  return id;
}

function stop(state, kind, id) {
  const timer = state.timers.get(id);
  if (timer?.kind === kind) {
    state.timers.delete(id);
    STOP[kind](timer.handle);
  }
  return true;
}

export function clearTimers(state) {
  for (const { kind, handle } of state.timers.values()) STOP[kind](handle);
  state.timers.clear();
}

export const timerOperations = {
  setTimeout: (state, ms, fn) => start(state, "timeout", fn, (fire) => setTimeout(fire, delayOf(ms))),
  setInterval: (state, ms, fn) => start(state, "interval", fn, (fire) => setInterval(fire, delayOf(ms))),
  setImmediate: (state, fn) => start(state, "immediate", fn, (fire) => setImmediate(fire)),
  clearTimeout: (state, id) => stop(state, "timeout", id),
  clearInterval: (state, id) => stop(state, "interval", id),
  clearImmediate: (state, id) => stop(state, "immediate", id),
  queueMicrotask(state, fn) {
    if (!inTime(state)) return false;
    queueMicrotask(() => {
      if (inTime(state)) run(fn);
    });
    return true;
  },
};
