import assert from "node:assert/strict";
import { test } from "node:test";
import { createModalHistory, MODAL_STATE_KEY, modalSerial } from "../../src/lib/modalHistory.ts";

// ---- 3. 返回键关弹层 / Back closes modals
function fakeHistory() {
  const entries: unknown[] = [{ other: "kept" }];
  let index = 0;
  const listeners: ((state: unknown) => void)[] = [];
  const queue: (() => void)[] = [];
  return {
    entries,
    listeners,
    queue,
    get index() {
      return index;
    },
    port: {
      get state() {
        return entries[index];
      },
      pushState(data: unknown) {
        entries.splice(index + 1);
        entries.push(data);
        index++;
      },
      back() {
        queue.push(() => {
          if (index > 0) {
            index--;
            for (const l of listeners) l(entries[index]);
          }
        });
      },
    },
    flush() {
      while (queue.length) queue.shift()!();
    },
    userBack() {
      this.port.back();
      this.flush();
    },
  };
}

test("Back closes the top layer, and closing a layer takes its history entry along", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  const closed: string[] = [];
  let releaseSheet = () => {};
  let releaseDialog = () => {};
  releaseSheet = mh.open(() => {
    closed.push("sheet");
    releaseSheet();
  });
  releaseDialog = mh.open(() => {
    closed.push("dialog");
    releaseDialog();
  });
  assert.equal(h.index, 2);
  assert.equal((h.port.state as Record<string, unknown>).other, "kept", "state of someone else survives the push");
  h.userBack();
  assert.deepEqual(closed, ["dialog"]);
  assert.equal(mh.depth(), 1);
  assert.equal(deferred.length, 0, "a layer closed by Back does not go back again");
  // 界面里关掉：下一拍退掉自己的条目 / Closed from the UI: its own entry is popped on the next tick.
  releaseSheet();
  deferred.shift()!();
  h.flush();
  assert.equal(h.index, 0);
  assert.equal(modalSerial(h.port.state, "t"), 0);
});

test("a layer opened while the last one still steps back stays open", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  mh.open(() => {})();
  for (const fn of deferred.splice(0)) fn();
  let closed = 0;
  const release = mh.open(() => {
    closed++;
    release();
  });
  // Only now does the browser finish the step back that the first layer asked for.
  h.flush();
  assert.equal(closed, 0);
  assert.equal(mh.depth(), 1);
  h.userBack();
  assert.equal(closed, 1);
  assert.equal(h.index, 0);
});

test("closing and opening at once leaves an entry that Back skips, and a busy layer stays", () => {
  const h = fakeHistory();
  const deferred: (() => void)[] = [];
  const mh = createModalHistory({ history: h.port, token: "t", defer: (fn) => deferred.push(fn) });
  h.listeners.push((state) => mh.popstate(state));
  const releaseA = mh.open(() => {});
  releaseA();
  let releaseB = () => {};
  const closed: string[] = [];
  releaseB = mh.open(() => {
    closed.push("B");
    releaseB();
  });
  for (const fn of deferred.splice(0)) fn();
  h.flush();
  assert.equal(h.index, 2, "the stale entry under B is not popped while B is current");
  h.userBack();
  assert.deepEqual(closed, ["B"]);
  assert.equal(h.index, 0, "landing on the orphan skips it");
  let busy = true;
  const releaseC = mh.open(
    () => {
      throw new Error("busy layer must not close");
    },
    () => busy,
  );
  h.userBack();
  assert.equal(mh.depth(), 1);
  assert.equal(modalSerial(h.port.state, "t") > 0, true, "busy layer re-pushed its entry");
  busy = false;
  releaseC();
  assert.equal((h.port.state as Record<string, unknown>)[MODAL_STATE_KEY] !== undefined, true);
});

test("a reload with open layers skips their entries and lands on the page", () => {
  const h = fakeHistory();
  const previous = createModalHistory({ history: h.port, token: "before" });
  previous.open(() => {});
  previous.open(() => {});
  assert.equal(h.index, 2);
  const current = createModalHistory({ history: h.port, token: "after" });
  h.listeners.push((state) => current.popstate(state));
  h.flush();
  assert.equal(h.index, 0);
  assert.deepEqual(h.port.state, { other: "kept" });
  let closed = 0;
  current.open(() => {
    closed++;
  });
  h.userBack();
  assert.equal(closed, 1);
  assert.equal(h.index, 0);
});
