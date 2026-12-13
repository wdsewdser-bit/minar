/** Restart display/poll timers with a fresh sample, never a backlog of ticks. */
export function visibleTimer(tick: () => void, ms: number, once = false) {
  let id: ReturnType<typeof setInterval> | undefined;
  function stop() {
    clearInterval(id);
    id = undefined;
  }
  function dispose() {
    stop();
    document.removeEventListener("visibilitychange", sync);
  }
  function fire() {
    if (once) dispose();
    tick();
  }
  function sync() {
    stop();
    if (!document.hidden) {
      if (!once) id = setInterval(fire, ms);
      fire();
    }
  }
  document.addEventListener("visibilitychange", sync);
  if (!document.hidden) id = setInterval(fire, ms);
  return dispose;
}
