/** Display clocks sample immediately on return, with no backlog of ticks. */
export function visibleClock(tick: () => void, ms: number) {
  let id: ReturnType<typeof setInterval> | undefined;
  function sync() {
    clearInterval(id);
    if (!document.hidden) {
      id = setInterval(tick, ms);
      tick();
    }
  }
  document.addEventListener("visibilitychange", sync);
  if (!document.hidden) id = setInterval(tick, ms);
  return () => {
    clearInterval(id);
    document.removeEventListener("visibilitychange", sync);
  };
}

/** Polls and retries count only visible time, including the first delay. */
export function visibleTimer(tick: () => void, ms: number, once = false) {
  let id: ReturnType<typeof setTimeout> | undefined;
  let remaining = ms;
  let deadline = 0;
  function start() {
    clearTimeout(id);
    deadline = performance.now() + remaining;
    id = setTimeout(() => {
      id = undefined;
      if (once) dispose();
      else {
        remaining = ms;
        start();
      }
      tick();
    }, remaining);
  }
  function dispose() {
    clearTimeout(id);
    document.removeEventListener("visibilitychange", sync);
  }
  function sync() {
    if (document.hidden) {
      if (id === undefined) return;
      clearTimeout(id);
      id = undefined;
      remaining = Math.max(0, deadline - performance.now());
    } else if (id === undefined) start();
  }
  document.addEventListener("visibilitychange", sync);
  if (!document.hidden) start();
  return dispose;
}

export function turnClock(running: boolean, update: (now: number) => void) {
  if (!running) return;
  update(Date.now());
  return visibleClock(() => update(Date.now()), 500);
}
