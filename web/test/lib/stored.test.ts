import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { afterEach, test } from "node:test";
import { runInNewContext } from "node:vm";
import { readStored, storedSignal, writeStored } from "../../src/lib/stored.ts";

const original = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
const setStorage = (value: unknown) => Object.defineProperty(globalThis, "localStorage", { configurable: true, value });

function storage(...saved: [string, string][]) {
  const data = new Map(saved);
  setStorage({
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => void data.set(key, value),
  });
  return data;
}

afterEach(() => {
  if (original) Object.defineProperty(globalThis, "localStorage", original);
  else Reflect.deleteProperty(globalThis, "localStorage");
});

test("a value saved by a release before 1.0 is used until a new one is saved", () => {
  const data = storage(["harness.size", "large"]);
  assert.equal(readStored("size"), "large");
  writeStored("size", "small");
  assert.equal(readStored("size"), "small");
  assert.equal(data.get("minar.size"), "small");
});

test("a stored signal starts with the saved value and falls back when that is missing or unknown", () => {
  const data = storage(["minar.size", "large"], ["minar.shape", "round"], ["minar.on", "false"]);
  assert.equal(storedSignal("size", ["small", "large"], "small")[0](), "large");
  assert.equal(storedSignal("shape", ["flat", "tall"], "flat")[0](), "flat");
  assert.equal(storedSignal("colour", ["red", "blue"], "blue")[0](), "blue");

  const [on, setOn] = storedSignal<boolean>("on", [true, false], true);
  assert.equal(on(), false);
  setOn(true);
  assert.equal(on(), true);
  assert.equal(data.get("minar.on"), "true");
});

test("a browser without storage keeps the value until the page closes", () => {
  setStorage(undefined);
  const [size, setSize] = storedSignal("size", ["small", "large"], "small");
  setSize("large");
  assert.equal(size(), "large");

  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    get: () => {
      throw new Error("blocked");
    },
  });
  assert.equal(readStored("size"), null);
  assert.doesNotThrow(() => writeStored("size", "small"));
});

test("the page starts in the saved theme and language, also when a release before 1.0 saved it", () => {
  const script = readFileSync(new URL("../../public/theme-init.js", import.meta.url), "utf8");
  const start = (saved: Record<string, string>, light = false) => {
    const dataset: Record<string, string> = {};
    const html: { dataset: typeof dataset; lang?: string } = { dataset };
    runInNewContext(script, {
      document: { documentElement: html },
      localStorage: { getItem: (key: string) => saved[key] ?? null },
      matchMedia: () => ({ matches: light }),
    });
    return html.lang ? { ...dataset, lang: html.lang } : dataset;
  };
  assert.deepEqual(start({}), { theme: "dark" });
  assert.deepEqual(start({ "harness.theme": "light", "harness.accent": "terra" }), { theme: "light", accent: "terra" });
  assert.deepEqual(start({ "harness.theme": "light", "minar.theme": "charcoal" }), { theme: "charcoal" });
  assert.deepEqual(start({ "minar.theme": "system" }, true), { theme: "light" });
  assert.deepEqual(start({ "minar.theme": "neon", "minar.accent": "pink" }), {});
  assert.deepEqual(start({ "minar.language": "zh" }), { theme: "dark", lang: "zh-CN" });
  assert.deepEqual(start({ "minar.skin": "claude", "minar.accent": "palette" }), {
    theme: "dark",
    accent: "palette",
    skin: "claude",
  });
  assert.deepEqual(start({ "minar.skin": "invalid" }), { theme: "dark" });
});
