import assert from "node:assert/strict";
import { test } from "node:test";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

test("a preview is not stored, and discarding brings back every appearance choice", async (t) => {
  const prefs = await load("/src/lib/prefs.ts");
  const dataset: Record<string, string> = {};
  const writes = new Map<string, string>();
  const saved = { theme: prefs.themePref(), accent: prefs.accentPref(), skin: prefs.skinPref() };
  const draft = { theme: "light", accent: "indigo", skin: "claude" };
  const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { setItem: writes.set.bind(writes) },
  });
  Object.assign(globalThis, { document: { documentElement: { dataset } } });
  t.after(() => {
    prefs.previewAppearance();
    prefs.setThemePref(saved.theme);
    prefs.setAccentPref(saved.accent);
    prefs.setSkinPref(saved.skin);
    Reflect.deleteProperty(globalThis, "document");
    if (storage) Object.defineProperty(globalThis, "localStorage", storage);
    else Reflect.deleteProperty(globalThis, "localStorage");
  });
  prefs.previewAppearance(draft);
  assert.deepEqual(dataset, draft);
  assert.deepEqual({ theme: prefs.themePref(), accent: prefs.accentPref(), skin: prefs.skinPref() }, saved);
  prefs.previewAppearance();
  assert.deepEqual(dataset, saved);
  assert.equal(writes.size, 0);
  prefs.previewAppearance(draft);
  prefs.setThemePref(draft.theme);
  prefs.setAccentPref(draft.accent);
  prefs.setSkinPref(draft.skin);
  prefs.previewAppearance();
  assert.deepEqual(dataset, draft);
  assert.equal(writes.get("minar.theme"), draft.theme);
  assert.equal(writes.get("minar.accent"), draft.accent);
  assert.equal(writes.get("minar.skin"), draft.skin);
});
