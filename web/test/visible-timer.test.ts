import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { visibleTimer } from "../src/visibility.ts";

test("only a running turn ticks and tab visibility suspends the clock", t => {
  const src = readFileSync(new URL("../src/Messages.tsx", import.meta.url), "utf8");
  assert.match(src, /if \(!props.running\) return;\s*setNow\(Date.now\(\)\);\s*const id = visibleTimer/);
  const doc = Object.assign(new EventTarget(), {hidden:false});
  Object.assign(globalThis, {document:doc});
  t.after(() => Reflect.deleteProperty(globalThis, "document"));
  t.mock.timers.enable({apis:["setInterval"]});
  let ticks=0;
  const stop=visibleTimer(()=>ticks++,500);
  t.mock.timers.tick(500);
  doc.hidden=true; doc.dispatchEvent(new Event("visibilitychange"));
  t.mock.timers.tick(3000);
  assert.equal(ticks,1);
  doc.hidden=false; doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(ticks,2);
  stop(); t.mock.timers.tick(500);
  assert.equal(ticks,2);
});

test("one-shot polls resume once and cancelled requests never wake", t => {
  const doc = Object.assign(new EventTarget(), { hidden: true });
  Object.assign(globalThis, { document: doc });
  t.after(() => Reflect.deleteProperty(globalThis, "document"));
  t.mock.timers.enable({ apis: ["setInterval"] });
  let calls = 0;
  const cancel = visibleTimer(() => calls++, 1200, true);
  visibleTimer(() => calls++, 1200, true);
  t.mock.timers.tick(4000);
  assert.equal(calls, 0);
  cancel();
  for (const hidden of [false, true, false]) {
    doc.hidden = hidden;
    doc.dispatchEvent(new Event("visibilitychange"));
    t.mock.timers.tick(4000);
  }
  assert.equal(calls, 1);
});

test("device connection only refreshes the list; pairing requires the button", () => {
  const src=readFileSync(new URL("../src/Devices.tsx",import.meta.url),"utf8");
  assert.deepEqual(src.match(/handleCreate/g),["handleCreate","handleCreate"]);
  assert.match(src,/async function handleCreate\(\)[\s\S]*await props.createPair\(\)[\s\S]*onClick=\{handleCreate\}/);
});
