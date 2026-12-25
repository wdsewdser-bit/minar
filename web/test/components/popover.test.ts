import assert from "node:assert/strict";
import { test } from "node:test";
import { listHighlight } from "../../src/components/listHighlight.ts";
import { computePopoverStyle, popoverInteractions } from "../../src/components/popoverPosition.ts";

function setup(explicitDismissal: boolean) {
  const trigger = new EventTarget(),
    panel = new EventTarget(),
    other = new EventTarget(),
    page = new EventTarget();
  let open = false,
    moves = 0;
  const focusRestored: boolean[] = [];
  const actions = popoverInteractions({
    isOpen: () => open,
    open: () => {
      open = true;
    },
    close: (restore) => {
      open = false;
      focusRestored.push(restore);
    },
    contains: (target) => target === panel || target === trigger,
    isInPanel: (target) => target === panel,
    movesTrigger: (target) => target === page,
    reposition: () => {
      moves++;
    },
    explicitDismissal: () => explicitDismissal,
  });
  return { trigger, panel, other, page, actions, focusRestored, open: () => open, moves: () => moves };
}

test("model capsule toggles on click; inside clicks and viewport changes do not dismiss it", () => {
  const p = setup(true);
  assert.equal(p.open(), false);
  p.actions.toggle();
  assert.equal(p.open(), true);
  p.actions.outside(p.panel); // model/effort selection within the panel
  p.actions.viewport(p.panel); // scrolling the model list
  p.actions.viewport(p.other); // layout change or page scroll
  assert.equal(p.moves(), 1);
  assert.equal(p.open(), true);
  p.actions.outside(p.trigger);
  p.actions.toggle();
  assert.equal(p.open(), false);
  assert.deepEqual(p.focusRestored, [true]);
});

test("model capsule closes on outside click or Esc, restoring focus only for Esc", () => {
  const p = setup(true);
  p.actions.toggle();
  p.actions.outside(p.other);
  assert.equal(p.open(), false);
  p.actions.toggle();
  assert.equal(p.actions.escape(), true);
  assert.equal(p.open(), false);
  assert.equal(p.actions.escape(), false);
  assert.deepEqual(p.focusRestored, [false, true]);
});

test("shared popovers close only when a viewport change moves their trigger", () => {
  const p = setup(false);
  p.actions.toggle();
  p.actions.viewport(p.other); // streaming output scrolls the chat behind a composer menu
  assert.equal(p.open(), true);
  p.actions.viewport(p.page); // window resize, or a scroller that holds the trigger
  assert.equal(p.open(), false);
  assert.equal(p.moves(), 0);
});

test("model list highlight follows mouse, stays consistent with arrow keys, and clears or falls back on leave", () => {
  const keys = ["anthropic\u0001haiku-5.5", "anthropic\u0001sonnet-4", "openai\u0001gpt-5"];
  const h = listHighlight();

  // Opening highlights nothing by itself.
  assert.equal(h.active(keys), null);

  // The highlight follows the pointer.
  h.hover(keys[1]);
  assert.equal(h.active(keys), keys[1]);
  h.hover(keys[2]);
  assert.equal(h.active(keys), keys[2]);

  // When the pointer leaves and no key was used, nothing is highlighted.
  h.leave();
  assert.equal(h.active(keys), null);

  // The arrow keys go on from the active item; the last action wins.
  h.hover(keys[1]);
  assert.equal(h.active(keys), keys[1]);
  assert.equal(h.move(keys, 1), keys[2]);
  assert.equal(h.active(keys), keys[2]);

  // The pointer on another item takes the highlight over from the keyboard.
  h.hover(keys[0]);
  assert.equal(h.active(keys), keys[0]);

  // When the pointer leaves, the last item of the keyboard is active again.
  h.leave();
  assert.equal(h.active(keys), keys[2]);

  // The up key wraps around; an active item that the search filtered out gives no stale key.
  assert.equal(h.move(keys, -1), keys[1]);
  assert.equal(h.active([keys[0], keys[2]]), null);
});

test("computePopoverStyle positions below trigger and auto-flips upward when bottom space is cramped", () => {
  const below = computePopoverStyle(
    { top: 240, bottom: 284, left: 320, right: 364 },
    { width: 390, height: 844 },
    { placement: "bottom-end", width: 200 },
  );
  assert.equal(below.position, "fixed");
  assert.equal(below.top, "290px");
  assert.equal(below.bottom, undefined);
  assert.equal(below.left, "164px");

  const flippedUp = computePopoverStyle(
    { top: 720, bottom: 764, left: 16, right: 60 },
    { width: 390, height: 844 },
    { placement: "bottom-start", width: 200 },
  );
  assert.equal(flippedUp.top, undefined);
  assert.equal(flippedUp.bottom, "130px");
  assert.equal(flippedUp.left, "16px");
});

test("a popover stays inside the window when its trigger lies outside, as behind the keyboard of a phone", () => {
  const window = { width: 390, height: 420 };
  const style = (top: number) => computePopoverStyle({ top, bottom: top + 44, left: 16, right: 60 }, window);
  assert.deepEqual([style(720).bottom, style(720)["max-height"]], ["8px", "404px"]);
  assert.deepEqual([style(-300).top, style(-300)["max-height"]], ["8px", "404px"]);
});
