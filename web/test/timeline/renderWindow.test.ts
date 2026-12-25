import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import {
  SLOT_ESTIMATE_PX,
  SLOT_INITIAL_TAIL,
  SLOT_KEEP_TAIL,
  SlotWindow,
  slotInitiallyMounted,
  slotPinned,
  slotScrollAdjust,
} from "../../src/features/timeline/renderWindow.ts";
import type { DurableEvent } from "../../src/types.ts";
import { sessionWith } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { ReplayTimeline } = await load("/test/replay/ReplayTimeline.tsx");

test("the newest turns stay mounted, placeholders keep their height, and only changes above the view move it", () => {
  assert.equal(slotInitiallyMounted(100 - SLOT_INITIAL_TAIL, 100), true);
  assert.equal(slotInitiallyMounted(100 - SLOT_INITIAL_TAIL - 1, 100), false);
  assert.equal(slotPinned(100 - SLOT_KEEP_TAIL, 100, false), true);
  assert.equal(slotPinned(3, 100, false), false);
  assert.equal(slotPinned(3, 100, true), true, "the running turn never unmounts");
  const win = new SlotWindow();
  assert.equal(win.placeholder("a"), SLOT_ESTIMATE_PX);
  assert.equal(win.unmount("a", 400), 400, "an unmounted slot keeps its exact height");
  win.record("b", 200);
  assert.equal(win.placeholder("never-seen"), 300, "unmeasured items use the running average");
  // 300 -> 500 above the viewport shifts by 200.
  assert.equal(win.mount("c", 500, -900, 0), 200);
  assert.equal(win.mount("d", 100, 50, 0), 0);
  assert.equal(win.mount("a", 400, -2000, 0), 0, "remounting at the measured height never jumps");
  // When actual DOM placeholder height differs from the drifted running average, mount() uses beforeHeight.
  assert.equal(win.mount("e", 600, -500, 0, 140), 460);
  assert.equal(slotScrollAdjust(-10, 0, 120, 80), -40);
});

test("without a page every turn is rendered", () => {
  const events: DurableEvent[] = [];
  const messages: unknown[] = [];
  for (let i = 0; i < 60; i++) {
    messages.push({ message_id: "u" + i, role: "user", text: "question " + i, created_at_ms: i * 10 });
    messages.push({
      message_id: "a" + i,
      role: "assistant",
      text: "answer " + i,
      created_at_ms: i * 10 + 1,
      run_id: "r" + i,
    });
  }
  const html = renderToString(() => ReplayTimeline({ session: sessionWith(events, messages) }));
  assert.equal((html.match(/class="msg-slot"/g) ?? []).length, 120);
  assert.doesNotMatch(html, /msg-slot-idle/);
  assert.match(html, /question 0/);
  assert.match(html, /answer 59/);
});
