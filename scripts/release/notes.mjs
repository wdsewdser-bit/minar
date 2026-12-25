// Prints the text of a release: what the change logs say about its version, in English and in Chinese.
//
//   node scripts/release/notes.mjs v1.0.0
//
// Fails when the tag does not fit the version in Cargo.toml, or when a change log does not mention it.

import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const CHANGE_LOGS = ["CHANGELOG.md", "CHANGELOG.zh-CN.md"];

/** The version of the program. */
export function cargoVersion(root) {
  return readFileSync(join(root, "Cargo.toml"), "utf8").match(/^version = "(.+)"$/m)[1];
}

/** What stands below the heading "## 1.2.3", which may have brackets and a date, up to the next one. */
export function section(text, version) {
  const parts = text.split(/^## /m).slice(1);
  const part = parts.find((candidate) => candidate.match(/^\[?([^\]\s]+)/)?.[1] === version);
  return part?.replace(/^.*\n?/, "").trim();
}

export function notes(root, tag) {
  const version = cargoVersion(root);
  if (tag !== "v" + version) throw new Error(`the tag is ${tag}, but the version in Cargo.toml is ${version}`);
  const texts = CHANGE_LOGS.map((file) => {
    const text = section(readFileSync(join(root, file), "utf8"), version);
    if (!text) throw new Error(`${file} says nothing about ${version}`);
    return text;
  });
  return texts.join("\n\n---\n\n");
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  console.log(notes(resolve(dirname(fileURLToPath(import.meta.url)), "../.."), process.argv[2]));
}
