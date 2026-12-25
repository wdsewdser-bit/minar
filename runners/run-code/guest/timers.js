// Timers. The host keeps them, so that none outlives its call: a script has only their numbers.
function checkCallback(name, callback) {
  if (typeof callback !== "function") {
    throw new _TypeError(`${name}: the "callback" argument must be of type function`);
  }
}

const startsTimer = (name) =>
  function (callback, delay, ...args) {
    checkCallback(name, callback);
    return bridge(name, _Number(delay) || 0, () => callback(...args));
  };

const guestTimers = {
  setTimeout: startsTimer("setTimeout"),
  setInterval: startsTimer("setInterval"),
  setImmediate(callback, ...args) {
    checkCallback("setImmediate", callback);
    return bridge("setImmediate", () => callback(...args));
  },
  clearTimeout: (id) => bridge("clearTimer", id),
  clearInterval: (id) => bridge("clearTimer", id),
  clearImmediate: (id) => bridge("clearTimer", id),
  queueMicrotask(callback) {
    checkCallback("queueMicrotask", callback);
    bridge("queueMicrotask", () => callback());
  },
};
