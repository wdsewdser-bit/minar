import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

test("catalog snapshot retains browser safety metadata alongside run_code", async () => {
  const {
    result: { tools },
  } = JSON.parse(await readFile(new URL("../fixtures/tools-list-no-catalog.json", import.meta.url), "utf8"));
  assert(tools.some((t) => t.name === "browser"));
  assert(tools.some((t) => t.name === "run_code"));
  const browser = tools.find((t) => t.name === "browser");
  assert.match(browser.description, /untrusted DATA/);
  assert(browser.inputSchema.properties.steps.items.properties.action.enum.includes("show_window"));
});
