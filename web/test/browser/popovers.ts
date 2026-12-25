import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS } from "../helpers/browser.ts";

test("menus and lists", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, keyboard, tab, seen, start }) => {
    const workspaces = `
      const list = backend.replies["session.list"];
      backend.replies["session.list"] = () => ({
        ...list(),
        workspaces: ["one", "two", "three"].map((name) => ({ workspace_id: name, path_display: "/work/" + name })),
      });
      backend.addSession("first", "Session")`;
    /** The name of the element with the focus when it has this role. */
    const focused = (role: string) =>
      evaluate(`document.activeElement.matches("[role=${role}]") ? document.activeElement.innerText : ""`);

    await t.test("the arrow keys reach the items of every kind of menu", async () => {
      await tab.resize(1440, 900);
      await start(workspaces);
      for (const [trigger, role] of [
        [".session-row .more-btn", "menuitem"],
        [".perm-tag", "menuitemradio"],
      ]) {
        await seen(`document.querySelector("${trigger}:not(:disabled)")`, trigger);
        await evaluate(`document.querySelector("${trigger}").click()`);
        await seen(`document.querySelector("[role=${role}]")`, role);
        await keyboard.press("ArrowDown");
        const first = await focused(role);
        await keyboard.press("ArrowDown");
        const second = await focused(role);
        assert.ok(first && second && first !== second, `${role}: ${first} → ${second}`);
        await keyboard.press("Escape");
        await seen(`!document.querySelector("[role=${role}]")`, "the closed menu");
      }
    });

    await t.test("the list of a field inside a dialog lies above the dialog", async () => {
      await tab.resize(1440, 900);
      await start(`backend.replies["session.create"] = () => ({}); ${workspaces}`);
      await seen("document.querySelector('.new-session:not(:disabled)')", "the button");
      await evaluate("document.querySelector('.new-session').click()");
      const choice = "[role=dialog] [aria-label^='Choose a known workspace']";
      await seen(`document.querySelector("${choice}")`, "the dialog");
      await evaluate(`document.querySelector("${choice}").click()`);
      const options = "[...document.querySelectorAll('[role=option]')]";
      await seen(`${options}.length === 3`, "the list");
      const onTop = await evaluate(`${options}.map((option) => {
        const { left, top, right, bottom } = option.getBoundingClientRect();
        return option.contains(document.elementFromPoint((left + right) / 2, (top + bottom) / 2));
      })`);
      assert.deepEqual(onTop, [true, true, true]);
      await keyboard.press("ArrowDown");
      assert.ok(await focused("option"));
    });

    await t.test("the model under the mouse and the one of the arrow keys stand out", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.models = ["demo-1", "demo-2", "demo-3", "demo-4"];
        backend.replies["session.update"] = () => ({ seq: "2" });
        backend.addSession("first", "Session")`);
      await seen("document.querySelector('.mt-pill:not(:disabled)')", "the model");
      await evaluate("document.querySelector('.mt-pill').click()");
      const rows = "[...document.querySelectorAll('.mt-models [role=option]')]";
      await seen(`${rows}.length === 4`, "the models");
      /** Numbers of the rows with another background than most rows. */
      const marked = () =>
        evaluate(`((colours) => colours.flatMap((colour, row) =>
          colours.filter((other) => other === colour).length === 1 ? [row] : []))(
          ${rows}.map((row) => getComputedStyle(row).backgroundColor))`);
      const middle = (row: number): Promise<[number, number]> =>
        evaluate(`(({ left, top, right, bottom }) => [(left + right) / 2, (top + bottom) / 2])(
          ${rows}[${row}].getBoundingClientRect())`);
      await tab.hover([1, 1]);
      assert.deepEqual(await marked(), [], "the chosen model has a tick instead");
      assert.deepEqual(await evaluate(`${rows}.map((row) => !!row.querySelector('.select-check'))`), [
        true,
        false,
        false,
        false,
      ]);
      await tab.hover(await middle(2));
      await seen(`${rows}[2].matches(':hover')`, "the mouse");
      assert.deepEqual(await marked(), [2]);
      await tab.hover([1, 1]);
      assert.deepEqual(await marked(), []);
      await evaluate(`${rows}[0].focus({ focusVisible: false })`);
      await keyboard.press("ArrowDown");
      await keyboard.press("ArrowDown");
      assert.deepEqual(await marked(), [1]);
      await keyboard.press("Enter");
      const chosen =
        "backend.calls.filter((call) => call.method === 'session.update').map((call) => call.params.patch)";
      await seen(`${chosen}.length`, "the choice");
      assert.match(JSON.stringify(await evaluate(chosen)), /demo-2/);
    });
  });
});
