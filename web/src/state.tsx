import { createMemo, createSignal } from "solid-js";
import { createInitialState, reduceState, type StateAction } from "./stateCore.ts";
import type { AppState } from "./types.ts";

export * from "./stateCore.ts";

/** A reducer-owned log changes by replacement or by append. Capture the length
 * separately: reading it from the old array after an append is too late. */
export function createLogMemo<T extends readonly unknown[]>(read: () => T) {
  const snapshot = createMemo(() => {
    const list = read();
    return { list, length: list.length };
  }, undefined, { equals: (a, b) => a?.list === b.list && a.length === b.length });
  return () => snapshot().list;
}

export function createAppStore(initial?: AppState) {
  const [state, setState] = createSignal<AppState>(initial ?? createInitialState());
  const dispatch = (action: StateAction) => {
    setState((prev) => reduceState(prev, action));
  };
  return { state, dispatch };
}
