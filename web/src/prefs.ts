import { createSignal } from "solid-js";

/** 界面偏好：主题与语言，存在本机浏览器 / UI preferences persisted in localStorage. */
export type ThemePref = "dark" | "light" | "charcoal" | "system";
export type LangPref = "zh" | "en";

const THEME_KEY = "harness.theme";
const LANG_KEY = "harness.lang";
const NOTIFY_KEY = "harness.notify";
const TIME_KEY = "harness.messageTime";
const ACCENT_KEY = "harness.accent";
const SIDEBAR_KEY = "harness.sidebarCollapsed";
const GROUP_KEY = "harness.sessionGroup";
const INSPECTOR_OPEN_KEY = "harness.inspectorOpen";
const INSPECTOR_TAB_KEY = "harness.inspectorTab";

/** 强调色预设；青为默认 / Accent presets; teal is the default. */
export type AccentPref = "teal" | "indigo" | "terra" | "graphite";
export const ACCENTS: ReadonlyArray<readonly [AccentPref, string]> = [
  ["teal", "青"],
  ["indigo", "靛蓝"],
  ["terra", "陶土"],
  ["graphite", "石墨"],
];
/** 会话列表分组方式 / How the session list is grouped. */
export type SessionGroupPref = "time" | "project";

function readPref<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const value = globalThis.localStorage?.getItem(key) as T | null;
    return value && allowed.includes(value) ? value : fallback;
  } catch {
    return fallback;
  }
}

function readBoolPref(key: string, fallback: boolean): boolean {
  try {
    const value = globalThis.localStorage?.getItem(key);
    if (value === "true" || value === "1") return true;
    if (value === "false" || value === "0") return false;
    return fallback;
  } catch {
    return fallback;
  }
}

/** 宽屏并排停靠；窄一些是右侧抽屉，手机是整屏 / Docked beside the timeline when wide, a drawer or full screen below. */
export const PANEL_DOCK_QUERY = "(min-width: 1180px)";
// 抽屉和整屏会盖住对话，没存过选择时只在能停靠的宽度展开 / A drawer covers the chat, so only a dockable width starts open.
const canDock = () => typeof matchMedia !== "function" || matchMedia(PANEL_DOCK_QUERY).matches;

const [themePref, setThemeSignal] = createSignal<ThemePref>(
  readPref(THEME_KEY, ["dark", "light", "charcoal", "system"] as const, "dark"),
);
const [langPref, setLangSignal] = createSignal<LangPref>(readPref(LANG_KEY, ["zh", "en"] as const, "zh"));
const [notifyPref, setNotifySignal] = createSignal<boolean>(readBoolPref(NOTIFY_KEY, false));
const [showTimePref, setShowTimeSignal] = createSignal<boolean>(readBoolPref(TIME_KEY, true));
const [accentPref, setAccentSignal] = createSignal<AccentPref>(
  readPref(ACCENT_KEY, ["teal", "indigo", "terra", "graphite"] as const, "teal"),
);
const [sidebarCollapsed, setSidebarSignal] = createSignal<boolean>(readBoolPref(SIDEBAR_KEY, false));
const [sessionGroupPref, setGroupSignal] = createSignal<SessionGroupPref>(
  readPref(GROUP_KEY, ["time", "project"] as const, "time"),
);
const [inspectorOpenPref, setInspectorOpenSignal] = createSignal<boolean>(readBoolPref(INSPECTOR_OPEN_KEY, canDock()));
export type InspectorTabId = "diff" | "context" | "jobs" | "agents" | "ledger" | "auto";
const [inspectorTabPref, setInspectorTabSignal] = createSignal<InspectorTabId>(
  readPref(INSPECTOR_TAB_KEY, ["diff", "context", "jobs", "agents", "ledger", "auto"] as const, "diff"),
);

export {
  accentPref,
  inspectorOpenPref,
  inspectorTabPref,
  langPref,
  notifyPref,
  sessionGroupPref,
  showTimePref,
  sidebarCollapsed,
  themePref,
};

export function setInspectorOpenPref(open: boolean): void {
  setInspectorOpenSignal(open);
  try {
    globalThis.localStorage?.setItem(INSPECTOR_OPEN_KEY, open ? "true" : "false");
  } catch {
    /* ignore */
  }
}

export function setInspectorTabPref(tab: InspectorTabId): void {
  setInspectorTabSignal(tab);
  try {
    globalThis.localStorage?.setItem(INSPECTOR_TAB_KEY, tab);
  } catch {
    /* ignore */
  }
}

export function setAccentPref(accent: AccentPref): void {
  setAccentSignal(accent);
  try {
    globalThis.localStorage?.setItem(ACCENT_KEY, accent);
  } catch {
    /* ignore */
  }
  applyTheme();
}

export function setSidebarCollapsed(collapsed: boolean): void {
  setSidebarSignal(collapsed);
  try {
    globalThis.localStorage?.setItem(SIDEBAR_KEY, collapsed ? "true" : "false");
  } catch {
    /* ignore */
  }
}

export function setSessionGroupPref(group: SessionGroupPref): void {
  setGroupSignal(group);
  try {
    globalThis.localStorage?.setItem(GROUP_KEY, group);
  } catch {
    /* ignore */
  }
}

/** 消息时间戳开关：默认开启，存在本机浏览器 / Message timestamps, on by default. */
export function setShowTimePref(enabled: boolean): void {
  setShowTimeSignal(enabled);
  try {
    globalThis.localStorage?.setItem(TIME_KEY, enabled ? "true" : "false");
  } catch {
    /* ignore */
  }
}

/** 跟随系统时按 prefers-color-scheme 取值 / Resolve "system" to the OS colour scheme. */
export function resolveTheme(pref: ThemePref, prefersLight: boolean): "dark" | "light" | "charcoal" {
  if (pref === "system") return prefersLight ? "light" : "dark";
  return pref;
}

const prefersLight = () => typeof matchMedia === "function" && matchMedia("(prefers-color-scheme: light)").matches;

/** The theme on the page: with the "system" preference it is the one the system asks for. */
export const [shownTheme, setShownTheme] = createSignal(resolveTheme(themePref(), prefersLight()));

let preview: { theme: ThemePref; accent: AccentPref } | undefined;

/** Preview changes only the document, never the saved preferences. */
export function previewAppearance(draft?: { theme: ThemePref; accent: AccentPref }) {
  preview = draft;
  applyTheme();
}

export function applyTheme(pref: ThemePref = preview?.theme ?? themePref()): void {
  if (typeof document === "undefined") return;
  document.documentElement.dataset.theme = setShownTheme(resolveTheme(pref, prefersLight()));
  document.documentElement.dataset.accent = preview?.accent ?? accentPref();
}

export function setThemePref(pref: ThemePref): void {
  setThemeSignal(pref);
  try {
    globalThis.localStorage?.setItem(THEME_KEY, pref);
  } catch {
    /* 隐私模式忽略 / ignore private mode */
  }
  applyTheme();
}

/** 语言开关目前只是占位：界面只提供中文 / Language switch is a placeholder; only Chinese is shipped. */
export function setLangPref(pref: LangPref): void {
  setLangSignal(pref);
  try {
    globalThis.localStorage?.setItem(LANG_KEY, pref);
  } catch {
    /* ignore */
  }
}

/** 离开模式桌面通知开关：默认关闭，存在本机浏览器 / Desktop notification toggle persisted in localStorage. */
export function setNotifyPref(enabled: boolean): void {
  setNotifySignal(enabled);
  try {
    globalThis.localStorage?.setItem(NOTIFY_KEY, enabled ? "true" : "false");
  } catch {
    /* ignore */
  }
}

/**
 * 去掉旧双语文案末尾的英文段，只显示中文 / Strip the trailing " / English" half of legacy bilingual strings.
 * 只删除不含中文的结尾段，避免误伤“供应商 / 账户”这类中文并列 / Only removes a trailing segment with no CJK.
 */
/**
 * 供应商状态原因：去掉英文半句；纯英文的原因（后端未本地化）按关键词给中文，不直接显示英文 /
 * Provider reason in Chinese; English-only reasons map to a Chinese summary by keyword.
 */
export function zhReason(text: string | null | undefined, available?: boolean): string {
  const t = zhOnly(text ?? "");
  if (!t || /[\u4e00-\u9fff]/.test(t)) return t;
  if (/login required|not logged in|sign in/i.test(t)) return "需要先登录，登录后重新检测";
  if (/key|credential|unauthori[sz]ed|401|403/i.test(t)) return "缺少或无效的密钥，请检查环境变量后重新检测";
  if (/timeout|timed out/i.test(t)) return "检测超时，请稍后重新检测";
  if (/unreachable|connect|refused|network/i.test(t)) return "无法连通，请检查地址和网络后重新检测";
  return available ? "可用" : "不可用，请重新检测";
}

export function zhOnly(text: string): string {
  if (!text) return text;
  // 分隔符前可能没有空格（如“…）/ Reachable…”）/ The separator may follow CJK punctuation without a space.
  return text.replace(/\s*\/\s(?=[A-Z])[^㐀-鿿＀-￯]*$/u, "").trimEnd();
}
