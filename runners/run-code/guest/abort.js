// AbortController and AbortSignal, and the controller that the end of the call aborts.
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
