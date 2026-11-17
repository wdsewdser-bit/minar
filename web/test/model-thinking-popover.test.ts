import { test } from "node:test";
import assert from "node:assert/strict";
import { popoverInteractions } from "../src/uiCore.ts";

function setup(explicitDismissal: boolean) {
  const trigger = new EventTarget(), panel = new EventTarget(), other = new EventTarget();
  let open = false, moves = 0;
  const focusRestored: boolean[] = [];
  const actions = popoverInteractions({
    isOpen: () => open,
    open: () => { open = true; },
    close: (restore) => { open = false; focusRestored.push(restore); },
    contains: (target) => target === panel || target === trigger,
    isInPanel: (target) => target === panel,
    reposition: () => { moves++; },
    explicitDismissal: () => explicitDismissal,
  });
  return { trigger, panel, other, actions, focusRestored, open: () => open, moves: () => moves };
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

test("shared popovers still dismiss on viewport changes unless opted in", () => {
  const p = setup(false);
  p.actions.toggle();
  p.actions.viewport(p.other);
  assert.equal(p.open(), false);
  assert.equal(p.moves(), 0);
});
