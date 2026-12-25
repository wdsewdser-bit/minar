import { test } from "node:test";
import { inApp, SCENARIO_MS, until } from "../helpers/browser.ts";

test("the page comes back in the language that was saved", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, tab, seen, start }) => {
    const button = (name: string) =>
      `[...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "${name}" && !b.disabled)`;
    const press = async (name: string) => {
      await seen(button(name), name);
      await evaluate(`${button(name)}.click()`);
    };
    await tab.resize(1440, 900);
    await start('backend.addSession("one", "Session")');
    await evaluate("document.querySelector('.global-actions .foot-btn').click()");
    await seen("document.querySelector('[data-section=appearance]')", "the settings page");
    await evaluate("document.querySelector('[data-section=appearance]').click(); window.beforeSaving = true");
    await press("中文");
    await press("Save");
    // The page loads itself again. Until it is there, nothing can answer.
    await until(() => evaluate("!window.beforeSaving && !!window.startApp").catch(() => false), "the page loads again");
    await evaluate("void startApp()");
    await seen("document.body.innerText.includes('新建会话')", "the Chinese page");
  });
});
