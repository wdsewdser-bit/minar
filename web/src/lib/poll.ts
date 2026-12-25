import { onCleanup } from "solid-js";
import { visibleTimer } from "./visibility.ts";

/**
 * Asks for a status again for as long as the last answer wants it. One request is in flight at a time, the answer to a
 * request from before stop() or refresh() is dropped, and a failed request does not end the polling.
 */
export function createPoll<T>(options: {
  load: () => Promise<T>;
  /** Takes the answer and returns the time until the next request, or null when there is nothing to wait for. */
  apply: (value: T) => number | null;
  failed?: (error: unknown) => void;
}) {
  let generation = 0;
  let disposed = false;
  let pace: number | null = null;
  let cancel: (() => void) | undefined;

  const stop = () => {
    generation++;
    cancel?.();
    cancel = undefined;
  };
  /** Asks again after the last known pace, or after the given one. */
  const resume = (ms = pace) => {
    stop();
    pace = ms;
    if (ms !== null && !disposed) cancel = visibleTimer(() => void refresh(), ms, true);
  };
  /** Asks now. The pace is used until an answer says otherwise, so it also covers a first request that fails. */
  const refresh = async (ms = pace) => {
    stop();
    if (disposed) return;
    pace = ms;
    const mine = generation;
    try {
      const value = await options.load();
      if (mine === generation) pace = options.apply(value);
    } catch (error) {
      if (mine === generation) options.failed?.(error);
    }
    if (mine === generation) resume();
  };

  /** Asks now if the next request is still waiting for its time. */
  const wake = () => {
    if (cancel) void refresh();
  };

  onCleanup(() => {
    disposed = true;
    stop();
  });
  return { refresh, resume, stop, wake };
}
