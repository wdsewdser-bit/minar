import assert from "node:assert/strict";
import test from "node:test";
import { formatCountdown, formatDuration, formatElapsed, formatTime, relativeTime } from "../../src/lib/format/time.ts";

test("a moment has a date only when it is not today, and a year only when it is not this year", () => {
  const now = new Date(2026, 10, 29, 14, 5).getTime();
  assert.equal(formatTime(new Date(2026, 10, 29, 0, 5).getTime(), now), "00:05");
  assert.equal(formatTime(new Date(2026, 10, 28, 23, 59).getTime(), now), "11月28日 23:59");
  assert.equal(formatTime(new Date(2025, 0, 2, 9, 7).getTime(), now), "2025年1月2日 09:07");
  assert.equal(formatTime(null, now), "—");
});

test("durations use the largest units that say enough", () => {
  assert.deepEqual([42, 1234, 60_000, 1_705_000, 7_380_000].map(formatDuration), [
    "42 ms",
    "1.2 s",
    "1 分 0 秒",
    "28 分 25 秒",
    "2 小时 3 分",
  ]);
  assert.equal(formatElapsed(59.9), "59 秒");
});

test("a countdown rounds up, so it shows 00:00 only at the end", () => {
  assert.deepEqual([90_000, 61_000, 200, 0, -5].map(formatCountdown), ["01:30", "01:01", "00:01", "00:00", "00:00"]);
});

test("list rows show how long ago something happened", () => {
  const now = new Date(2026, 10, 29, 14, 5).getTime();
  assert.equal(relativeTime(undefined, now), "");
  assert.deepEqual(
    [10_000, 300_000, 3 * 3_600_000, 2 * 86_400_000].map((ago) => relativeTime(now - ago, now)),
    ["刚刚", "5 分钟前", "3 小时前", "11月27日"],
  );
});
