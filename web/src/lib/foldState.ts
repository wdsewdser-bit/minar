import { createSignal, getListener, onCleanup, type Signal } from "solid-js";

/** Folds that were opened or closed, by a stable id, so rows that streaming events rebuild keep their state. */
const folds = new Map<string, boolean>();
/** Notifies the readers of one fold. It goes with the last of them: a long session shows thousands of folds. */
const foldReaders = new Map<string, { count: number; signal: Signal<undefined> }>();

export function isFoldOpen(id: string, fallback = false): boolean {
  if (getListener()) {
    const entry = foldReaders.get(id) ?? { count: 0, signal: createSignal(undefined, { equals: false }) };
    foldReaders.set(id, entry);
    entry.count++;
    onCleanup(() => {
      if (--entry.count === 0) foldReaders.delete(id);
    });
    entry.signal[0]();
  }
  return folds.get(id) ?? fallback;
}

export function setFoldOpen(id: string, open: boolean): void {
  if (folds.get(id) === open) return;
  folds.set(id, open);
  foldReaders.get(id)?.signal[1](undefined);
}
