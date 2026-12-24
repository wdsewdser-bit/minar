import { createEffect, createSignal, onCleanup } from "solid-js";

const SHOWN_MS = 8000;

/** The answer to what the user did last. It goes away by itself. */
export function createActionFeedback() {
  const [actionFeedback, setActionFeedback] = createSignal("");
  createEffect(() => {
    const message = actionFeedback();
    if (!message) return;
    const timer = setTimeout(() => setActionFeedback((prev) => (prev === message ? "" : prev)), SHOWN_MS);
    onCleanup(() => clearTimeout(timer));
  });
  return { actionFeedback, setActionFeedback };
}
