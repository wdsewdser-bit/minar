import { createSignal } from "solid-js";

/** 界面偏好：主题与语言，存在本机浏览器 / UI preferences persisted in localStorage. */
export type ThemePref = "dark" | "light" | "system";
export type LangPref = "zh" | "en";

const THEME_KEY = "harness.theme";
const LANG_KEY = "harness.lang";

function readPref<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const value = globalThis.localStorage?.getItem(key) as T | null;
    return value && allowed.includes(value) ? value : fallback;
  } catch {
    return fallback;
  }
}

const [themePref, setThemeSignal] = createSignal<ThemePref>(readPref(THEME_KEY, ["dark", "light", "system"] as const, "dark"));
const [langPref, setLangSignal] = createSignal<LangPref>(readPref(LANG_KEY, ["zh", "en"] as const, "zh"));
export { themePref, langPref };

/** 跟随系统时按 prefers-color-scheme 取值 / Resolve "system" to the OS colour scheme. */
export function resolveTheme(pref: ThemePref, prefersLight: boolean): "dark" | "light" {
  if (pref === "system") return prefersLight ? "light" : "dark";
  return pref;
}

export function applyTheme(pref: ThemePref = themePref()): void {
  if (typeof document === "undefined") return;
  const light = typeof matchMedia === "function" && matchMedia("(prefers-color-scheme: light)").matches;
  document.documentElement.dataset.theme = resolveTheme(pref, light);
  document.documentElement.dataset.accent = "indigo";
}

export function setThemePref(pref: ThemePref): void {
  setThemeSignal(pref);
  try { globalThis.localStorage?.setItem(THEME_KEY, pref); } catch { /* 隐私模式忽略 / ignore private mode */ }
  applyTheme(pref);
}

/** 语言开关目前只是占位：界面只提供中文 / Language switch is a placeholder; only Chinese is shipped. */
export function setLangPref(pref: LangPref): void {
  setLangSignal(pref);
  try { globalThis.localStorage?.setItem(LANG_KEY, pref); } catch { /* ignore */ }
}

/**
 * 去掉旧双语文案末尾的英文段，只显示中文 / Strip the trailing " / English" half of legacy bilingual strings.
 * 只删除不含中文的结尾段，避免误伤“供应商 / 账户”这类中文并列 / Only removes a trailing segment with no CJK.
 */
export function zhOnly(text: string): string {
  if (!text) return text;
  return text.replace(/\s\/\s(?=[A-Z])[^㐀-鿿＀-￯]*$/u, "").trimEnd();
}
