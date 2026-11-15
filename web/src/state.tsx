import { createSignal } from "solid-js";
import { createInitialState, reduceState, type StateAction } from "./stateCore.ts";
import type { AppState } from "./types.ts";

export * from "./stateCore.ts";

export function createAppStore(initial?: AppState) {
  const [state, setState] = createSignal<AppState>(initial ?? createInitialState());
  const dispatch = (action: StateAction) => {
    setState((prev) => reduceState(prev, action));
  };
  return { state, dispatch };
}
