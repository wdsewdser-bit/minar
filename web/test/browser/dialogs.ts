import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, SCENARIO_MS, until } from "../helpers/browser.ts";

test("nested layers of a page", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/dialogs.tsx", async (evaluate, keyboard, tab) => {
    const focused = () => evaluate("document.activeElement.id || document.activeElement.ariaLabel");
    const layers = () => evaluate("document.querySelectorAll('[role=dialog]').length");
    /** Opens the page again. It draws its buttons only after it has loaded. */
    const visit = async () => {
      await tab.reload();
      await until(() => evaluate("Boolean(document.getElementById('background'))"), "the buttons of the page");
    };
    const open = async (id: string, count: number) => {
      await evaluate(`${id}.focus(); ${id}.click()`);
      await until(async () => (await layers()) === count, `${count} open layers`);
    };

    for (const width of [1440, 390]) {
      await t.test(`the focus stays in the top layer, Escape closes one layer, at ${width} px`, async () => {
        await tab.resize(width, 844);
        await visit();
        await open("background", 1);
        await until(async () => (await focused()) === "Close", "the focus moves into the sheet");
        await keyboard.press("Tab", { shift: true });
        await until(async () => (await focused()) === "logout", "from the first control to the last");
        await keyboard.press("Tab");
        await until(async () => (await focused()) === "Close", "and back");

        await open("logout", 2);
        await until(async () => (await focused()) === "confirm", "the focus moves into the dialog");
        await evaluate("background.focus()");
        assert.equal(await focused(), "confirm", "the page below does not take the focus");
        await keyboard.press("Escape");
        await until(async () => (await layers()) === 1, "the dialog closes");
        await until(
          async () => (await focused()) === "logout",
          "the focus returns to the button that opened the dialog",
        );
        await keyboard.press("Escape");
        await until(async () => (await layers()) === 0, "the sheet closes");
        await until(async () => (await focused()) === "background", "the focus returns to the page");
      });
    }

    await t.test("a click beside a layer closes it, a press that began inside it does not", async () => {
      await tab.resize(1440, 844);
      await visit();
      const middle = (id: string): Promise<[number, number]> =>
        evaluate(
          `{ const r = document.getElementById("${id}").getBoundingClientRect(); [r.x + r.width / 2, r.y + r.height / 2] }`,
        );
      const outside: [number, number] = [20, 20];
      await open("background", 1);
      await open("logout", 2);
      const inside = await middle("confirm");
      await tab.drag(inside, outside);
      await tab.drag(outside, inside);
      assert.equal(await layers(), 2);
      await tab.drag(outside, outside);
      assert.equal(await layers(), 1, "only the dialog on top");
      await tab.drag(outside, outside);
      assert.equal(await layers(), 0);

      await open("background", 1);
      await open("logout", 2);
      await evaluate("document.getElementById('confirm').click()");
      await tab.drag(outside, outside);
      await keyboard.press("Escape");
      assert.equal(await layers(), 2, "a dialog that is working stays until it is done");
    });

    await t.test("Back closes one layer at a time and stays on the page", async () => {
      await visit();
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

    const dialogText = () => evaluate("document.querySelector('[role=dialog]')?.innerText ?? ''");
    const layersGone = () => until(() => evaluate("!history.state?.minarModal"), "the entries of the layers are gone");

    await t.test("a dialog that is still being downloaded says so, and gives way to the real one", async () => {
      await visit();
      await evaluate("usage.focus()");
      assert.equal(await evaluate("usage.click(), document.querySelector('[role=dialog]')"), null, "no flash");
      await until(async () => /Loading Usage details/.test(await dialogText()), "the dialog that waits");
      await evaluate("download.finish()");
      await until(async () => (await focused()) === "copy", "the focus moves into the real dialog");
      assert.equal(await layers(), 1);
      await keyboard.press("Escape");
      assert.equal(await layers(), 0);
      assert.equal(await focused(), "usage", "the focus returns to the button that opened the first dialog");
      await layersGone();

      assert.ok(await evaluate("usage.click(), document.querySelector('[role=dialog] #copy') !== null"), "kept");
      await keyboard.press("Escape");
      await layersGone();
    });

    await t.test("a dialog can be closed while it is being downloaded, and does not come back", async () => {
      await visit();
      await open("usage", 1);
      await keyboard.press("Escape");
      assert.equal(await layers(), 0);
      assert.equal(await focused(), "usage");
      await evaluate("download.finish()");
      assert.equal(await layers(), 0);
      await layersGone();
    });

    await t.test("a dialog whose download failed can be tried again", async () => {
      await visit();
      await open("usage", 1);
      await evaluate("download.fail()");
      await until(async () => /Usage details did not load.*offline/s.test(await dialogText()), "the reason");
      await evaluate(
        "[...document.querySelectorAll('[role=dialog] button')].find((b) => b.innerText === 'Try again').click()",
      );
      await evaluate("download.finish()");
      await until(async () => (await focused()) === "copy", "the real dialog");
      await keyboard.press("Escape");
      assert.equal(await focused(), "usage");
      await layersGone();
    });
  });
});
