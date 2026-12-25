import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { server } from "../../src/i18n/zh/server.ts";

const src = new URL("../../src/", import.meta.url);
const area = new URL("i18n/zh/", src);
const list = (folder: URL) =>
  readdirSync(folder, { recursive: true, encoding: "utf8" }).map((path) => path.replaceAll("\\", "/"));
const read = (path: string) => readFileSync(new URL(path, src), "utf8");
const sources = list(src).filter((path) => /\.tsx?$/.test(path) && !path.startsWith("i18n/zh"));

/** English and Chinese texts of the page. */
const entries: [english: string, chinese: string][] = [];
for (const file of readdirSync(area)) {
  if (file === "server.ts") continue;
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

test("the server writes every text of its catalog, and the translation takes only values of that text", () => {
  const crates = new URL("../../../crates/", import.meta.url);
  const bridge = new URL("../../../bridge/claude/", import.meta.url);
  const rust = list(crates)
    .filter((path) => path.endsWith(".rs") && !/tests?[/.]/.test(path))
    .map((path) => new URL(path, crates));
  const scripts = readdirSync(bridge)
    .filter((file) => file.endsWith(".mjs"))
    .map((file) => new URL(file, bridge));
  const code = [...rust, ...scripts]
    .map((file) => readFileSync(file, "utf8"))
    .join("\n")
    // A text may go on in the next line, and its values may have names.
    .replace(/\\\r?\n\s*/g, "")
    .replace(/\$?\{[^{}\s]*\}/g, "{}");
  const written = (text: string) => {
    const literal = JSON.stringify(text.replaceAll("{n}", "{}"));
    return code.includes(literal) || code.includes(`\`${literal.slice(1, -1)}\``);
  };
  for (const [english, chinese] of Object.entries(server)) {
    // "Timed out: {}" is a label and what is behind it.
    assert.ok(written(english) || written(english.replace(/: \{\}$/, "")), `the server does not say: ${english}`);
    const values = english.match(/\{n?\}/g)?.length ?? 0;
    for (const [, place] of chinese.matchAll(/\{(\w*)\}/g))
      assert.ok(Number(place) >= 1 && Number(place) <= values, `{${place}} in the translation of: ${english}`);
  }
});

test("the page has no Chinese text of its own outside the catalog", () => {
  /** They know texts of the server or data in Chinese. */
  const readers = [
    "features/ledger/ledgerView.ts",
    "features/timeline/squash.ts",
    "features/timeline/toolText.ts",
    "features/usage/quotaWarning.ts",
    "i18n/serverText.ts",
    "i18n/translate.ts",
    "lib/errors.ts",
    "state/selectors.ts",
  ];
  const chinese = sources.filter((path) => /\p{Script=Han}/u.test(read(path)));
  assert.deepEqual(chinese.sort(), readers);
});
