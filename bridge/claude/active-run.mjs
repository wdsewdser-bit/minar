// What the running turn holds: its SDK query or CLI process, its input and its abort signal.

/**
 * Every turn and every stop takes the run over. Whoever held it before learns that from the function which take() gave
 * it, and must then touch nothing any more.
 */
export class ActiveRun {
  #generation = 0;
  reading = false;
  query = null;
  child = null;
  input = null;
  abort = null;

  /** Returns a function that says whether the caller still holds the run. */
  take() {
    const generation = ++this.#generation;
    return () => this.#generation === generation;
  }

  get empty() {
    return !this.reading && !this.query && !this.child;
  }

  /** A child stays here when nobody confirmed its exit: no new turn may start beside it. */
  release({ keepChild = false } = {}) {
    this.reading = false;
    this.query = null;
    if (!keepChild) this.child = null;
    this.input = null;
    this.abort = null;
  }
}
