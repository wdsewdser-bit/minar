import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, until } from "./browser.ts";

test("a number field keeps what is typed and reports only finished numbers", { timeout: 35000 }, async (t) => {
  await inBrowser(t, "test/replay/settings-fields.tsx", async (evaluate, keyboard) => {
    await until(() => evaluate("typeof window.settings === 'function'").catch(() => false), "settings fixture");
    const field = (label: string) => `document.querySelector('input[aria-label="${label}"]')`;
    const edit = (label: string) => evaluate(`(${field(label)}.focus(), ${field(label)}.select())`);
    const shown = (label: string) => evaluate(`${field(label)}.value`);
    const stored = (key: string) => evaluate(`window.settings().${key}`);
    const threshold = "自动续跑概率阈值";

    await edit(threshold);
    await keyboard.type("0.95");
    assert.equal(await shown(threshold), "0.95");
    assert.equal(await stored("early_stop_threshold"), 0.95);

    // An empty field is an unfinished edit, not the number 0.
    await edit(threshold);
    await keyboard.press("Backspace");
    assert.equal(await shown(threshold), "");
    assert.equal(await stored("early_stop_threshold"), 0.95);
    await keyboard.press("Tab");
    assert.equal(await shown(threshold), "0.95");

    // A number outside the range is not stored while typing and becomes the nearest limit afterwards.
    await edit(threshold);
    await keyboard.type("0.5");
    assert.equal(await stored("early_stop_threshold"), 0.95);
    await keyboard.press("Enter");
    assert.equal(await shown(threshold), "0.85");
    assert.equal(await stored("early_stop_threshold"), 0.85);

    // Whole numbers: the first digits are below the minimum of 100 ms.
    const timeout = "回合末决策超时";
    await edit(timeout);
    await keyboard.type("2500");
    assert.equal(await shown(timeout), "2500");
    assert.equal(await stored("early_stop_timeout_ms"), 2500);
    await keyboard.press("Tab");

    // The field follows changes from outside, for example "discard".
    await evaluate("window.patch({ early_stop_timeout_ms: 6000 })");
    assert.equal(await shown(timeout), "6000");
  });
});
