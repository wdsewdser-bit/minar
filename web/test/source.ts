import { readFileSync } from "node:fs";

/**
 * Text of a file below web/src with every run of whitespace collapsed to one space.
 * Assertions on source text use it so that they do not depend on line breaks or indentation.
 */
export const flatSource = (name: string): string =>
  readFileSync(new URL(`../src/${name}`, import.meta.url), "utf8").replace(/\s+/g, " ");

/** The first style rule whose selector is exactly `selector`, up to its closing brace. Comments are ignored. */
export const cssRule = (selector: string, file = "styles.css"): string | undefined =>
  flatSource(file)
    .replace(/\/\*.*?\*\//g, "")
    .split("}")
    .map((rule) => rule.trim())
    .find((rule) => rule.startsWith(`${selector} {`));
