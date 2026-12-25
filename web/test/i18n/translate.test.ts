import assert from "node:assert/strict";
import { test } from "node:test";

/** The module as a page loads it that has this language saved. */
async function page(saved: string | null) {
  const own = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { getItem: (name: string) => (name === "minar.language" ? saved : null) },
  });
  try {
    return await import(`../../src/i18n/translate.ts?${saved}`);
  } finally {
    if (own) Object.defineProperty(globalThis, "localStorage", own);
    else Reflect.deleteProperty(globalThis, "localStorage");
  }
}

test("the page is in English unless this browser has saved Chinese", async () => {
  for (const [saved, language, text] of [
    [null, "en", "Language"],
    ["en", "en", "Language"],
    ["fr", "en", "Language"],
    ["zh", "zh", "语言"],
  ] as const) {
    const { t, ...shown } = await page(saved);
    assert.deepEqual([shown.language, t("Language")], [language, text], String(saved));
  }
});

test("a text takes values and elements, and English has a form for one", async () => {
  const { t, count, rich } = await page(null);
  assert.equal(t("{a} of {b}, {a}", { a: 1, b: "two" }), "1 of two, 1");
  assert.equal(count(1, "{n} file", "{n} files"), "1 file");
  assert.equal(count(0, "{n} file", "{n} files"), "0 files");
  const code = { tag: "code" };
  assert.deepEqual(rich("Run {command} first", { command: code }), ["Run ", code, " first"]);
});
