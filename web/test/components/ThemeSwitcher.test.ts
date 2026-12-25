import assert from "node:assert/strict";
import test from "node:test";
import { shortcut } from "../../src/lib/shortcut.ts";
import { findAll, mountServer, mountWith, stubPage } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();

test("the switch marks the theme that is on the page, also when the system chooses it", async (t) => {
  let light = true;
  const { document } = stubPage(t);
  Object.assign(document, { documentElement: { dataset: {} } });
  const matchMedia = () => ({ matches: light });
  Object.assign(globalThis, { matchMedia });
  t.after(() => Reflect.deleteProperty(globalThis, "matchMedia"));

  const { applyTheme, setThemePref } = await load("/src/lib/prefs.ts");
  const { ThemeSwitcher } = await load("/src/components/ThemeSwitcher.tsx");
  const { root, dispose } = mountWith(nodes, ThemeSwitcher, {});
  t.after(dispose);
  const marked = () =>
    findAll(root, (node) => node.props["aria-checked"] === true).map((node) => node.props["data-theme-choice"]);

  setThemePref("charcoal");
  assert.deepEqual(marked(), ["charcoal"]);
  setThemePref("system");
  assert.deepEqual(marked(), ["light"]);
  light = false;
  applyTheme();
  assert.deepEqual(marked(), ["dark"], "the system changed its colours");
});

test("a shortcut is written the way the keyboard shows it", () => {
  assert.equal(shortcut("Ctrl+Shift+O", false), "Ctrl+Shift+O");
  assert.equal(shortcut("Ctrl+Shift+O", true), "⇧⌘O");
  assert.equal(shortcut("Ctrl+K", true), "⌘K");
});
