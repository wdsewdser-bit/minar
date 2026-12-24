import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, until } from "./browser.ts";

test("the App in a browser", { timeout: 110_000 }, async (t) => {
  await inBrowser(t, "test/replay/app.tsx", async (evaluate, _keyboard, tab) => {
    const seen = (expression: string, label: string, ms?: number) => until(() => evaluate(expression), label, ms);
    /** Prepares the server, starts the App and waits for its first subscription. Compiling the App takes long. */
    const start = async (
      prepare: string,
      ready = "backend.calls.some((call) => call.method === 'event.subscribe')",
    ) => {
      await tab.reload();
      await evaluate(`${prepare}; void startApp()`);
      await seen(ready, "the App starts", 40_000);
    };

    await t.test("a login that failed while offline is restored when the network is back", async () => {
      await start(
        "backend.online = false; backend.addSession('one', 'Kept session')",
        "document.body.innerText.includes('尚未登录')",
      );
      await evaluate("backend.online = true; dispatchEvent(new Event('online')); undefined");
      // Sooner than the regular retry, which comes after five seconds.
      await seen("document.body.innerText.includes('Kept session')", "the session list", 3000);
      assert.equal(await evaluate("document.body.innerText.includes('尚未登录')"), false);
    });
  });
});
