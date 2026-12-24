import assert from "node:assert/strict";
import { test } from "node:test";
import { dialogBackdropInteractions } from "../src/uiCore.ts";

// A press inside and release outside can produce a click on their common ancestor.
const backdrop = new EventTarget();
const confirm = new EventTarget();

test("pressing confirm with a custom title and releasing outside does not discard the dialog", () => {
  let open = true;
  const modal = dialogBackdropInteractions(
    () => false,
    () => {
      open = false;
    },
  );
  modal.pointerDown({ target: confirm, currentTarget: backdrop });
  modal.click({ target: backdrop, currentTarget: backdrop });
  assert.equal(open, true, "press started on confirm: the draft dialog must remain open");
});

test("a deliberate backdrop click dismisses an idle dialog but not a busy one", () => {
  let busy = true;
  let closeCount = 0;
  const modal = dialogBackdropInteractions(
    () => busy,
    () => {
      closeCount++;
    },
  );
  const event = { target: backdrop, currentTarget: backdrop };
  modal.pointerDown(event);
  modal.click(event);
  assert.equal(closeCount, 0);
  busy = false;
  modal.pointerDown(event);
  modal.click(event);
  assert.equal(closeCount, 1);
});
