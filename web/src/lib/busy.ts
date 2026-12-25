import { createSignal, untrack } from "solid-js";

/** Lets one action run at a time. `busy` names the running one, so that its button can say so. */
export function createBusy() {
  const [busy, setBusy] = createSignal("");
  /** Answers undefined without a call when another action is still running. */
  const runBusy = async <T>(name: string, action: () => Promise<T>): Promise<T | undefined> => {
    if (untrack(busy)) return undefined;
    setBusy(name);
    try {
      return await action();
    } finally {
      setBusy("");
    }
  };
  return { busy, runBusy };
}
