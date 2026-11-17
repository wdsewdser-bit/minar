// Strict public quota projection: never forward SDK credentials or raw responses.
export function usageWindows(response, at = Date.now()) {
  const windows = [];
  for (const id of ['five_hour', 'seven_day', 'seven_day_opus', 'seven_day_sonnet', 'seven_day_oauth_apps']) {
    const w = response?.rate_limits?.[id];
    if (typeof w?.utilization !== 'number' || !Number.isFinite(w.utilization)) continue;
    const reset = typeof w.resets_at === 'string' ? Date.parse(w.resets_at) : NaN;
    windows.push({ id, used_percent: Math.max(0, Math.min(100, w.utilization)), reset_at_ms: Number.isFinite(reset) ? reset : null, observed_at_ms: at, source: 'claude:usage' });
  }
  return windows;
}
export function rateLimitWindow(info, at = Date.now()) {
  if (!['five_hour','seven_day','seven_day_opus','seven_day_sonnet'].includes(info?.rateLimitType) || typeof info?.utilization !== 'number' || !Number.isFinite(info.utilization)) return [];
  return [{ id: info.rateLimitType, used_percent: Math.max(0,Math.min(100,info.utilization * 100)), reset_at_ms: Number.isFinite(info.resetsAt) ? info.resetsAt * 1000 : null, observed_at_ms: at, source: 'claude:rate_limit_event' }];
}
export function mergeWindows(previous, incoming) {
  const merged=new Map((previous || []).map(w=>[w.id,w]));
  for (const w of incoming) merged.set(w.id,w);
  return [...merged.values()];
}
