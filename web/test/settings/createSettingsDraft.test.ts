import assert from "node:assert/strict";
import test from "node:test";
import { createSettingsDraft } from "../../src/features/settings/drafts/createSettingsDraft.ts";

test("saving a settings snapshot advances the baseline without losing newer edits", async () => {
  let resolve!: (value: { threshold: number }) => void;
  const draft = createSettingsDraft({
    key: "quota",
    label: "quota",
    canSave: () => true,
    load: async () => ({ threshold: 90 }),
    persist: (submitted) =>
      new Promise((done) => {
        assert.equal(submitted.threshold, 55);
        resolve = done;
      }),
  });
  await draft.load();
  draft.edit({ threshold: 55 });
  const pending = draft.saveItems()[0].run();
  await draft.load(); // A section remount must not reload over the draft.
  draft.edit({ threshold: 40 });
  resolve({ threshold: 55 });
  await pending;
  assert.equal(draft.draft()?.threshold, 40);
  assert.equal(draft.dirty(), true);
  draft.discard();
  assert.equal(draft.draft()?.threshold, 55);
  assert.equal(draft.dirty(), false);
});

test("a settings draft names the single changed settings and hands the saved state to persist", async () => {
  const seen: unknown[] = [];
  const draft = createSettingsDraft({
    key: "quota",
    label: "quota",
    canSave: () => true,
    load: async () => ({ enabled: true, threshold: 90 }),
    persist: async (submitted, baseline) => {
      seen.push(submitted, baseline);
      return submitted;
    },
    fields: [
      ["switch", (d) => d.enabled],
      ["limit", (d) => d.threshold],
    ],
  });
  await draft.load();
  assert.deepEqual(draft.dirtyLabels(), []);
  draft.edit({ threshold: 55 });
  assert.deepEqual(draft.dirtyLabels(), ["limit"]);
  const [item] = draft.saveItems();
  assert.equal(item.label, "limit");
  await item.run();
  assert.deepEqual(seen, [
    { enabled: true, threshold: 55 },
    { enabled: true, threshold: 90 },
  ]);
  assert.deepEqual(draft.dirtyLabels(), []);
});
