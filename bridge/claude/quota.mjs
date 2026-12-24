// Strict public quota projection: never forward SDK credentials or raw responses.
// libuv's monotonic clock is host-wide on Windows, Linux and macOS. Encode a
// PID tie-breaker for samples started in the same clock tick in different bridges.
let lastSampleTick = 0n;
export function quotaSampleOrder() {
  const tick = process.hrtime.bigint();
  lastSampleTick = tick > lastSampleTick ? tick : lastSampleTick + 1n;
  return (lastSampleTick << 32n) | BigInt(process.pid);
}

const WINDOW_IDS = ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet", "seven_day_oauth_apps"];
export function usageWindows(response, at = Date.now()) {
  const windows = [];
  for (const id of WINDOW_IDS) {
    const w = response?.rate_limits?.[id];
    if (typeof w?.utilization !== "number" || !Number.isFinite(w.utilization)) continue;
    const reset = typeof w.resets_at === "string" ? Date.parse(w.resets_at) : NaN;
    windows.push({
      id,
      used_percent: Math.max(0, Math.min(100, w.utilization)),
      reset_at_ms: Number.isFinite(reset) ? reset : null,
      observed_at_ms: at,
      source: "claude:usage",
    });
  }
  return windows;
}
export function rateLimitWindow(info, at = Date.now()) {
  return WINDOW_IDS.flatMap((id) => {
    const unified = info?.unifiedWindows?.[id];
    const primary = info?.rateLimitType === id ? info : null;
    const w = Number.isFinite(unified?.utilization) ? unified : primary;
    const rejected = primary?.status === "rejected";
    if (!rejected && !Number.isFinite(w?.utilization)) return [];
    const reset = rejected ? (primary.resetsAt ?? w?.resetsAt) : w.resetsAt;
    return [
      {
        id,
        used_percent: rejected ? 100 : Math.max(0, Math.min(100, w.utilization * 100)),
        reset_at_ms: Number.isFinite(reset) ? reset * 1000 : null,
        observed_at_ms: at,
        source: "claude:rate_limit_event",
      },
    ];
  });
}
export function mergeWindows(previous, incoming) {
  const merged = new Map((previous || []).map((w) => [w.id, w]));
  for (const w of incoming) merged.set(w.id, w);
  return [...merged.values()];
}
