// Timers. The host keeps them, so that none outlives its call.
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
