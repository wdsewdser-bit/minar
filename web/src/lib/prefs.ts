import { createSignal } from "solid-js";
import { LANGUAGES, type Language, language, t } from "../i18n/translate.ts";
import { storedSignal } from "./stored.ts";

const THEMES = ["dark", "light", "charcoal", "system"] as const;
export type ThemePref = (typeof THEMES)[number];

export const SKINS = [
  ["classic", t("Original Minar")],
  ["claude", t("Claude style")],
  ["chatgpt", t("ChatGPT style")],
] as const;
export type SkinPref = (typeof SKINS)[number][0];

export const ACCENTS = [
  ["teal", t("Teal")],
  ["indigo", t("Indigo")],
  ["terra", t("Terracotta")],
  ["graphite", t("Graphite")],
  ["palette", t("Palette accent")],
] as const;
export type AccentPref = (typeof ACCENTS)[number][0];

/** How the session list is grouped. */
const SESSION_GROUPS = ["time", "project"] as const;
export type SessionGroupPref = (typeof SESSION_GROUPS)[number];

const INSPECTOR_TABS = ["diff", "context", "jobs", "agents", "ledger", "auto"] as const;
export type InspectorTabId = (typeof INSPECTOR_TABS)[number];

const ON_OFF = [true, false] as const;

/** From this width on the inspector stands beside the timeline. Below it is a drawer, on a phone it fills the screen. */
export const PANEL_DOCK_QUERY = "(min-width: 1180px)";
// A drawer covers the chat, so without a saved choice the inspector starts open only where it stands beside it.
const canDock = () => typeof matchMedia !== "function" || matchMedia(PANEL_DOCK_QUERY).matches;

// The page changes before the settings script runs: public/theme-init.js reads these three names as well.
/** The language from the next start of the page on. The present one is `language` in i18n/translate.ts. */
export const [languagePref, setLanguagePref] = storedSignal<Language>("language", LANGUAGES, language);
const [themePref, saveTheme] = storedSignal<ThemePref>("theme", THEMES, "dark");
const [skinPref, saveSkin] = storedSignal<SkinPref>(
  "skin",
  SKINS.map(([id]) => id),
  "classic",
);
const [accentPref, saveAccent] = storedSignal<AccentPref>(
  "accent",
  ACCENTS.map(([id]) => id),
  "teal",
);

export { accentPref, skinPref, themePref };

export const [notifyPref, setNotifyPref] = storedSignal<boolean>("notify", ON_OFF, false);
/** Whether messages show their time. */
export const [showTimePref, setShowTimePref] = storedSignal<boolean>("messageTime", ON_OFF, true);
export const [sidebarCollapsed, setSidebarCollapsed] = storedSignal<boolean>("sidebarCollapsed", ON_OFF, false);
export const [sessionGroupPref, setSessionGroupPref] = storedSignal<SessionGroupPref>(
  "sessionGroup",
  SESSION_GROUPS,
  "time",
);
export const [inspectorOpenPref, setInspectorOpenPref] = storedSignal<boolean>("inspectorOpen", ON_OFF, canDock());
export const [inspectorTabPref, setInspectorTabPref] = storedSignal<InspectorTabId>(
  "inspectorTab",
  INSPECTOR_TABS,
  "diff",
);

/** The theme that a preference means: "system" follows the operating system. */
export function resolveTheme(pref: ThemePref, prefersLight: boolean): "dark" | "light" | "charcoal" {
  if (pref === "system") return prefersLight ? "light" : "dark";
  return pref;
}

const prefersLight = () => typeof matchMedia === "function" && matchMedia("(prefers-color-scheme: light)").matches;

/** The theme on the page: with the "system" preference it is the one the system asks for. */
export const [shownTheme, setShownTheme] = createSignal(resolveTheme(themePref(), prefersLight()));

let preview: { theme: ThemePref; accent: AccentPref; skin?: SkinPref } | undefined;

/** Shows a theme and an accent on the page without saving them. Without a draft, the saved ones come back. */
export function previewAppearance(draft?: { theme: ThemePref; accent: AccentPref; skin?: SkinPref }) {
  preview = draft;
  applyTheme();
}

export function applyTheme(pref: ThemePref = preview?.theme ?? themePref()): void {
  if (typeof document === "undefined") return;
  document.documentElement.dataset.theme = setShownTheme(resolveTheme(pref, prefersLight()));
  document.documentElement.dataset.accent = preview?.accent ?? accentPref();
  document.documentElement.dataset.skin = preview?.skin ?? skinPref();
}

export function setThemePref(pref: ThemePref): void {
  saveTheme(pref);
  applyTheme();
}

export function setSkinPref(skin: SkinPref): void {
  saveSkin(skin);
  applyTheme();
}

export function setAccentPref(accent: AccentPref): void {
  saveAccent(accent);
  applyTheme();
}
