import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { turnClock, visibleTimer } from "../../src/lib/visibility.ts";

function tab(t: TestContext, hidden = false) {
  const doc = Object.assign(new EventTarget(), { hidden });
  Object.assign(globalThis, { document: doc });
  t.after(() => Reflect.deleteProperty(globalThis, "document"));
  t.mock.timers.enable({ apis: ["setInterval", "setTimeout", "Date"] });
  t.mock.method(performance, "now", () => Date.now());
  return (hidden: boolean) => {
    doc.hidden = hidden;
    doc.dispatchEvent(new Event("visibilitychange"));
  };
}

test("only a running turn ticks; returning samples the wall clock immediately", (t) => {
  const hide = tab(t);
  const times: number[] = [];
  const update = (now: number) => times.push(now);
  assert.equal(turnClock(false, update), undefined);
  t.mock.timers.tick(500);
  assert.deepEqual(times, []);
  const stop = turnClock(true, update)!;
  t.mock.timers.tick(500);
  hide(true);
  t.mock.timers.tick(3000);
  assert.deepEqual(times, [500, 1000]);
  hide(false);
  assert.deepEqual(times, [500, 1000, 4000]);
  stop();
  t.mock.timers.tick(500);
  assert.equal(times.length, 3);
});

test("periodic checks keep the remaining foreground time across multiple tab switches", (t) => {
  const hide = tab(t);
  const hour = 3600_000;
  let calls = 0;
  const stop = visibleTimer(() => calls++, 12 * hour);
  for (let i = 0; i < 2; i++) {
    t.mock.timers.tick(5 * hour);
    hide(true);
    t.mock.timers.tick(24 * hour);
    hide(false);
  }
  t.mock.timers.tick(2 * hour - 1);
  assert.equal(calls, 0);
  t.mock.timers.tick(1);
  assert.equal(calls, 1);
  t.mock.timers.tick(12 * hour);
  assert.equal(calls, 2);
  stop();
});

test("one-shot retries preserve their delay and cancelled requests never wake", (t) => {
  const hide = tab(t, true);
  let calls = 0;
  const cancel = visibleTimer(() => calls++, 1200, true);
  visibleTimer(() => calls++, 1200, true);
  t.mock.timers.tick(4000);
  cancel();
  hide(false);
  t.mock.timers.tick(400);
  hide(true);
  t.mock.timers.tick(4000);
  hide(false);
  t.mock.timers.tick(799);
  assert.equal(calls, 0);
  t.mock.timers.tick(1);
  assert.equal(calls, 1);
  hide(true);
  hide(false);
  t.mock.timers.tick(4000);
  assert.equal(calls, 1);
});
