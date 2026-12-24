import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, SCENARIO_MS } from "../helpers/browser.ts";

test("large counts never push an inspector tab out of reach", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/inspector-tabs.tsx", async (evaluate) => {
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
