import type { JSX } from "solid-js";
import { readStored } from "../lib/stored.ts";
import type { zh } from "./zh.ts";

export const LANGUAGE_NAMES = { en: "English", zh: "中文" };
export type Language = keyof typeof LANGUAGE_NAMES;
export const LANGUAGES = Object.keys(LANGUAGE_NAMES) as Language[];

declare const __MINAR_ALT_SETTINGS__: boolean;
const saved = readStored("language");
const defaultLanguage = typeof __MINAR_ALT_SETTINGS__ !== "undefined" && __MINAR_ALT_SETTINGS__ ? "zh" : "en";
/** The language of this page. It changes only when the page loads again, so constants of a module may hold texts. */
export const language: Language = LANGUAGES.find((known) => known === saved) ?? defaultLanguage;

/** How numbers and dates are written, for Intl. */
export const locale = language === "zh" ? "zh-CN" : "en";

/** Every module with a text waits for this. If the file does not arrive, the page is in English. */
const chinese = language === "zh" ? await import("./zh.ts").catch(() => undefined) : undefined;
const texts: Partial<Record<string, string>> = chinese?.zh ?? {};
/** The texts of the server and their translation, for serverText.ts. Empty on an English page. */
export const serverTexts: Record<string, string> = chinese?.server ?? {};

/** The texts of the page. The English one is the key of the translation in zh/. */
export type Text = keyof typeof zh;
type Names<T extends string> = T extends `${string}{${infer Name}}${infer Rest}` ? Name | Names<Rest> : never;
type Values<Name extends string> = [Name] extends [never] ? [] : [values: Record<Name, string | number>];

const translated = (text: string) => texts[text] ?? text;
const fill = (text: string, values: Record<string, string | number> = {}) =>
  translated(text).replace(/\{(\w+)\}/g, (_, name) => String(values[name]));

/** A text in the language of the page: t("Settings"), t("Saved {name}", { name }). */
export function t<T extends Text>(text: T, ...[values]: Values<Names<T>>): string {
  return fill(text, values);
}

/** A text about a number: count(n, "{n} file", "{n} files"). The translation belongs to the last one. */
export function count<T extends Text>(
  n: number,
  one: string,
  many: T,
  ...[values]: Values<Exclude<Names<T>, "n">>
): string {
  return fill(language === "en" && n === 1 ? one : many, { ...values, n });
}

/** A text with elements in it: rich("Run {command} first", { command: <code>npm ci</code> }). */
export function rich<T extends Text>(text: T, values: Record<Names<T>, JSX.Element>): JSX.Element {
  const parts = translated(text).split(/\{(\w+)\}/);
  return parts.map((part, place) => (place % 2 ? values[part as Names<T>] : part));
}
