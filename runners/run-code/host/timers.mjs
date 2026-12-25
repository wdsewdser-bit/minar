// Timers of the script. The host keeps them, so that none outlives its call.
import { callGuest, isCallMutable } from "../call.mjs";

function start(state, arm, callback, isRepeated = false) {
  if (!isCallMutable(state)) return 0;
  const id = ++state.timerSeq;
  const fire = () => {
    if (!isRepeated) state.timers.delete(id);
    callGuest(callback);
  };
  state.timers.set(id, arm(fire));
  return id;
}

function stop(timer) {
  // Each of the two leaves alone what is not its own.
  clearTimeout(timer);
  clearImmediate(timer);
}

export function clearTimers(state) {
  for (const timer of state.timers.values()) stop(timer);
  state.timers.clear();
}

export const timerOperations = {
  setTimeout: (state, ms, callback) => start(state, (fire) => setTimeout(fire, ms), callback),
  setInterval: (state, ms, callback) => start(state, (fire) => setInterval(fire, ms), callback, true),
  setImmediate: (state, callback) => start(state, setImmediate, callback),
  clearTimer(state, id) {
    stop(state.timers.get(id));
    state.timers.delete(id);
  },
  queueMicrotask(state, callback) {
    queueMicrotask(() => {
      if (isCallMutable(state)) callGuest(callback);
    });
  },
};
