// The globals of the script. They are those of node, except for what is left out on purpose:
// - Buffer.poolSize, Buffer.copyBytesFrom, and the parent, offset and inspect of a Buffer
// - crypto.hash, and what is no hash, HMAC or random value; of subtle all but digest; callbacks of random values
// - EventTarget, Event and DOMException: errors have the name and the code that node gives them, but are plain errors
// - AbortSignal.timeout and AbortSignal.any; URL.createObjectURL
// - ref and unref of timers: their handles are numbers
// - a clone of a signal, an encoder or a hash: node gives an empty object, structuredClone refuses them here
for (const Class of [
  GuestAbortController,
  GuestAbortSignal,
  GuestTextDecoder,
  GuestTextEncoder,
  GuestURL,
  GuestURLSearchParams,
]) {
  _Object.defineProperty(Class.prototype, _Symbol.toStringTag, { value: Class.name, configurable: true });
  globalThis[Class.name] = Class;
}
_Object.assign(globalThis, {
  Buffer: GuestBuffer,
  path: guestPath,
  crypto: guestCrypto,
  structuredClone: guestStructuredClone,
  atob: guestAtob,
  btoa: guestBtoa,
  console: capturedConsole,
  h,
  setTimeout: wrappedSetTimeout,
  clearTimeout: wrappedClearTimeout,
  setInterval: wrappedSetInterval,
  clearInterval: wrappedClearInterval,
  setImmediate: wrappedSetImmediate,
  clearImmediate: wrappedClearImmediate,
  queueMicrotask: wrappedQueueMicrotask,
});
