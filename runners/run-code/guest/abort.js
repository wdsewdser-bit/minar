// AbortController and AbortSignal, and the controller that the end of the call aborts.
let abortSignal;

const GuestAbortSignal = class AbortSignal {
  #aborted = false;
  #reason;
  // Each listener, and whether it is called only once.
  #listeners = new _Map();
  #onabort = null;
  #callOnabort = (event) => {
    if (typeof this.#onabort === "function") this.#onabort(event);
  };

  get aborted() {
    return this.#aborted;
  }
  get reason() {
    return this.#reason;
  }
  get onabort() {
    return this.#onabort;
  }
  set onabort(handler) {
    this.#onabort = handler ?? null;
    this.addEventListener("abort", this.#callOnabort);
  }
  addEventListener(type, listener, options) {
    if (type === "abort" && listener && !this.#listeners.has(listener)) {
      this.#listeners.set(listener, _Boolean(options?.once));
    }
  }
  removeEventListener(type, listener) {
    if (type === "abort") this.#listeners.delete(listener);
  }
  throwIfAborted() {
    if (this.#aborted) throw this.#reason;
  }

  static abort(reason) {
    const signal = new GuestAbortSignal();
    abortSignal(signal, reason);
    return signal;
  }

  static {
    abortSignal = (signal, reason = errorNamed("AbortError", "This operation was aborted", 20)) => {
      if (signal.#aborted) return;
      signal.#aborted = true;
      signal.#reason = reason;
      const event = { type: "abort", target: signal };
      for (const [listener, once] of [...signal.#listeners]) {
        // One that ran before may have removed this one.
        if (!signal.#listeners.has(listener)) continue;
        if (once) signal.#listeners.delete(listener);
        try {
          if (typeof listener === "function") listener.call(signal, event);
          else listener.handleEvent(event);
        } catch {}
      }
    };
  }
};

const GuestAbortController = class AbortController {
  #signal = new GuestAbortSignal();

  get signal() {
    return this.#signal;
  }
  abort(reason) {
    abortSignal(this.#signal, reason);
  }
};

const hostController = new GuestAbortController();
bridge("onAbort", (code, message) => {
  hostController.abort(makeCodedError(code || "ABORT_ERR", message || "call aborted"));
});
