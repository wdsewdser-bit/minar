import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const css = ["tokens.css", "base.css"]
  .map((name) => readFileSync(new URL(`../../src/styles/${name}`, import.meta.url), "utf8"))
  .join("\n")
  .replace(/\/\*[\s\S]*?\*\//g, "");
type Declarations = Record<string, string>;

/** What the rules for exactly this selector declare, the last one wins. */
function declared(selector: string): Declarations {
  const found: Declarations = {};
  for (const rule of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    if (!rule[1].split(",").some((part) => part.trim() === selector)) continue;
    for (const [, name, value] of rule[2].matchAll(/([\w-]+)\s*:\s*([^;]+);/g)) found[name] = value.trim();
  }
  return found;
}

function luminance(hex: string, brightness = 1): number {
  const full = hex.length === 4 ? hex.replace(/[^#]/g, "$&$&") : hex;
  const [r, g, b] = [1, 3, 5]
    .map((at) => Math.min(1, (Number.parseInt(full.slice(at, at + 2), 16) / 255) * brightness))
    .map((v) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/** Contrast of text on a background as WCAG defines it. Ordinary text needs 4.5. */
function contrast(text: string, background: string, brightness = 1): number {
  const [light, dark] = [luminance(text, brightness), luminance(background, brightness)].sort((a, b) => b - a);
  return (light + 0.05) / (dark + 0.05);
}

const THEMES = ["dark", "charcoal", "light"];
function variables(theme: string, accent: string): Declarations {
  return {
    ...declared(":root"),
    ...declared("[data-theme]"),
    ...declared(`[data-theme="${theme}"]`),
    ...declared(`[data-accent="${accent}"]`),
    ...declared(`[data-theme="${theme}"][data-accent="${accent}"]`),
  };
}
function colour(value: string, vars: Declarations): string {
  const name = value.match(/^var\((--[\w-]+)\)$/)?.[1];
  return name ? colour(vars[name], vars) : value;
}

test("secondary text can be read on every surface in every theme", () => {
  const low: string[] = [];
  for (const theme of THEMES) {
    const vars = variables(theme, "teal");
    for (const text of ["--mute", "--sub"])
      for (const surface of ["--bg", "--side", "--surface", "--sunken", "--hover"]) {
        const ratio = contrast(colour(vars[text], vars), colour(vars[surface], vars));
        if (!(ratio >= 4.5)) low.push(`${theme} ${text} on ${surface} ${ratio.toFixed(2)}`);
      }
  }
  assert.deepEqual(low, []);
});

test("the tints follow the accent", () => {
  for (const theme of THEMES)
    for (const accent of ["teal", "indigo", "terra", "graphite"])
      for (const tint of ["--ac-soft", "--ac-border"])
        assert.match(variables(theme, accent)[tint], /var\(--ac\)/, `${theme}/${accent} ${tint}`);
});

test("the text of a filled button can be read in every theme and accent, also under the mouse", () => {
  const low = new Set<string>();
  for (const theme of THEMES)
    for (const accent of ["teal", "indigo", "terra", "graphite"]) {
      const vars = variables(theme, accent);
      for (const button of [".btn-primary", ".btn-danger"]) {
        const rule = declared(button);
        const hover = declared(`${button}:hover:not(:disabled)`);
        const hoverBrightness = Number(hover.filter?.match(/brightness\(([\d.]+)\)/)?.[1] ?? 1);
        for (const [background, brightness] of [
          [rule.background, 1],
          [hover.background ?? rule.background, hoverBrightness],
        ] as const) {
          const ratio = contrast(colour(rule.color, vars), colour(background, vars), brightness);
          if (!(ratio >= 4.5)) low.add(`${theme}/${accent} ${button} ${background} ×${brightness} ${ratio.toFixed(2)}`);
        }
      }
    }
  assert.deepEqual([...low], []);
});
