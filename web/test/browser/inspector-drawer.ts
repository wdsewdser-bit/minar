import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, SCENARIO_MS, until } from "../helpers/browser.ts";

test("the inspector drawer is a modal layer, the docked inspector is not", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/inspector-drawer.tsx", async (evaluate, keyboard) => {
    const focused = () => evaluate("document.activeElement.id || document.activeElement.className");
    const focusInside = () => evaluate("!!document.activeElement.closest('.wb-inspector')");
    const isOpen = () => evaluate("window.drawer.open()");
    const openFromButton = async () => {
      await evaluate("document.querySelector('#opener').focus()");
      await keyboard.press("Enter");
      await until(focusInside, "focus moves into the drawer");
    };

    await openFromButton();
    assert.equal(await evaluate("!!document.querySelector('.wb-inspector[role=dialog][aria-modal=true]')"), true);
    for (let i = 0; i < 12; i++) {
      await keyboard.press("Tab");
      assert.equal(await focusInside(), true, `Tab ${i + 1} stays inside`);
    }

    // Escape leaves a detail view first and the drawer after that; focus returns to where it came from.
    await evaluate("window.drawer.setDetail(true)");
    await keyboard.press("Escape");
    assert.deepEqual([await isOpen(), await evaluate("window.drawer.detail()")], [true, false]);
    await keyboard.press("Escape");
    assert.equal(await isOpen(), false);
    await until(async () => (await focused()) === "opener", "focus returns to the opener");

    // The browser's Back button closes the drawer instead of leaving the page.
    await until(() => evaluate("!history.state?.minarModal"), "the closed drawer leaves the history");
    await openFromButton();
    await evaluate("history.back()");
    await until(async () => !(await isOpen()), "Back closes the drawer");
    assert.equal(await evaluate("!!window.drawer"), true);

    await evaluate("window.drawer.setDocked(true)");
    await evaluate("document.querySelector('#behind').focus()");
    await evaluate("window.drawer.setOpen(true)");
    assert.equal(await focused(), "behind");
    assert.equal(await evaluate("document.querySelector('.wb-inspector').getAttribute('aria-modal')"), null);
    await keyboard.press("Escape");
    assert.equal(await isOpen(), true);
  });
});
