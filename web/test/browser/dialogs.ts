import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, SCENARIO_MS, until } from "../browser.ts";

test("nested layers of a page", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/dialogs.tsx", async (evaluate, keyboard, tab) => {
    const focused = () => evaluate("document.activeElement.id || document.activeElement.ariaLabel");
    const layers = () => evaluate("document.querySelectorAll('[role=dialog]').length");
    const open = async (id: string, count: number) => {
      await evaluate(`${id}.focus(); ${id}.click()`);
      await until(async () => (await layers()) === count, `${count} open layers`);
    };

    for (const width of [1440, 390]) {
      await t.test(`the focus stays in the top layer, Escape closes one layer, at ${width} px`, async () => {
        await tab.resize(width, 844);
        await tab.reload();
        await open("background", 1);
        await until(async () => (await focused()) === "关闭", "the focus moves into the sheet");
        await keyboard.press("Tab", { shift: true });
        assert.equal(await focused(), "logout", "from the first control to the last");
        await keyboard.press("Tab");
        assert.equal(await focused(), "关闭", "and back");

        await open("logout", 2);
        await until(async () => (await focused()) === "confirm", "the focus moves into the dialog");
        await evaluate("background.focus()");
        assert.equal(await focused(), "confirm", "the page below does not take the focus");
        await keyboard.press("Escape");
        assert.equal(await layers(), 1);
        assert.equal(await focused(), "logout", "the focus returns to the button that opened the dialog");
        await keyboard.press("Escape");
        assert.equal(await layers(), 0);
        assert.equal(await focused(), "background");
        // A closed layer leaves the history a moment later, which would stop the next page load.
        await until(() => evaluate("!history.state?.minarModal"), "the entries of the layers are gone");
      });
    }

    await t.test("Back closes one layer at a time and stays on the page", async () => {
      await tab.reload();
      await evaluate("history.replaceState({ base: true }, '')");
      const url = await evaluate("location.href");
      await open("background", 1);
      await open("logout", 2);
      await evaluate("history.back()");
      await until(async () => (await layers()) === 1, "the dialog closes");
      await evaluate("history.back()");
      await until(async () => (await layers()) === 0, "the sheet closes");
      assert.equal(await evaluate("location.href"), url);

      // A layer that the page closes itself takes its history entry with it, so the next Back leaves the page.
      await open("background", 1);
      await keyboard.press("Escape");
      await until(() => evaluate("history.state?.base"), "the entry of the page itself");
    });

    await t.test("a reload with open layers skips their history entries", async () => {
      await open("background", 1);
      await open("logout", 2);
      assert.ok(await evaluate("history.state.minarModal"));
      await evaluate("location.reload()");
      await until(
        () => evaluate("!!window.background && history.state?.base === true").catch(() => false),
        "the entry of the page itself",
      );
      assert.equal(await layers(), 0);
    });
  });
});
