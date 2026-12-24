import assert from "node:assert/strict";
import { test } from "node:test";
import { trapFocusTarget } from "../../src/lib/focusTrap.ts";

test("Tab goes round inside a dialog", () => {
  const input = { id: "title" };
  const cancel = { id: "cancel" };
  const confirm = { id: "confirm" };
  const focusables = [input, cancel, confirm];

  assert.equal(trapFocusTarget(focusables, confirm, false), input);
  assert.equal(trapFocusTarget(focusables, input, false), undefined);
  assert.equal(trapFocusTarget(focusables, cancel, false), undefined);

  assert.equal(trapFocusTarget(focusables, input, true), confirm);
  assert.equal(trapFocusTarget(focusables, confirm, true), undefined);

  assert.equal(trapFocusTarget(focusables, null, false), input);
  assert.equal(trapFocusTarget(focusables, null, true), confirm);
});
