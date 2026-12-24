import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, until } from "./browser.ts";

test("large counts never push an inspector tab out of reach", { timeout: 35000 }, async (t) => {
  await inBrowser(t, "test/replay/inspector-tabs.tsx", async (evaluate) => {
    await until(
      () => evaluate("typeof window.probeInspectorTabs === 'function'").catch(() => false),
      "inspector tab fixture",
    );
    // Docked panel, docked panel in a narrow window, full-width drawer on a small phone.
    for (const width of [392, 348, 320]) {
      assert.deepEqual(
        await evaluate(`window.probeInspectorTabs(${width})`),
        {
          missed: [],
          picked: ["diff", "context", "jobs", "agents", "ledger", "auto", "close"],
          scrolls: false,
        },
        `panel width ${width}`,
      );
    }
  });
});
