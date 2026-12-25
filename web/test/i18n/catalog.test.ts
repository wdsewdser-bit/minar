import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";

const src = new URL("../../src/", import.meta.url);
const area = new URL("i18n/zh/", src);
const read = (path: string) => readFileSync(new URL(path, src), "utf8");
const sources = readdirSync(src, { recursive: true, encoding: "utf8" })
  .map((path) => path.replaceAll("\\", "/"))
  .filter((path) => /\.tsx?$/.test(path) && !path.startsWith("i18n/zh"));

/** English and Chinese texts of the page. */
const entries: [english: string, chinese: string][] = [];
for (const file of readdirSync(area)) {
  const [texts] = Object.values((await import(new URL(file, area).href)) as Record<string, Record<string, string>>);
  entries.push(...Object.entries(texts));
}

test("a text is translated once, takes the same values in both languages and is in use", () => {
  const code = sources.map(read).join("\n");
  const values = (text: string) => (text.match(/\{\w+\}/g) ?? []).sort();
  const seen = new Set<string>();
  for (const [english, chinese] of entries) {
    assert.ok(!seen.has(english), `translated twice: ${english}`);
    seen.add(english);
    assert.deepEqual(values(chinese), values(english), english);
    assert.ok(code.includes(JSON.stringify(english)) || code.includes(`'${english}'`), `not in use: ${english}`);
  }
});

test("the page has no Chinese text of its own outside the catalog", () => {
  /** They know texts of the server or data in Chinese. */
  const readers = [
    "features/ledger/ledgerView.ts",
    "features/timeline/squash.ts",
    "features/timeline/toolText.ts",
    "features/usage/quotaWarning.ts",
    "i18n/translate.ts",
    "lib/errors.ts",
    "lib/text.ts",
    "state/selectors.ts",
  ];
  const chinese = sources.filter((path) => /\p{Script=Han}/u.test(read(path)));
  assert.deepEqual(chinese.sort(), readers);
});
