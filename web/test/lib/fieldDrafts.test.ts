import assert from "node:assert/strict";
import { test } from "node:test";
import { runSaveItems } from "../../src/features/settings/settingsSave.ts";
import { createFieldDrafts } from "../../src/lib/fieldDrafts.ts";

test("only the latest edits are sent, and a partly failed save keeps just the rest", async () => {
  const fields = createFieldDrafts();
  const calls: string[] = [];
  fields.edit("win", "window", 1, 2, async () => calls.push("obsolete"));
  fields.edit("win", "window", 1, null, async () => calls.push("reset"));
  fields.edit("toggle", "enabled", false, true, async () => {
    throw new Error("offline");
  });
  assert.equal(fields.read("win", 1), null);
  assert.deepEqual(calls, []);
  const results = await runSaveItems(fields.saveItems());
  assert.deepEqual(
    results.map((r) => r.ok),
    [true, false],
  );
  assert.deepEqual(calls, ["reset"]);
  assert.deepEqual(
    fields.saveItems().map((i) => i.key),
    ["toggle"],
  );
  fields.edit("toggle", "enabled", false, false, async () => {});
  assert.equal(fields.saveItems().length, 0);
});
