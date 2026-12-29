import { t } from "../i18n/translate.ts";
import {
  inspectorOpenPref,
  setInspectorOpenPref,
  setSidebarCollapsed,
  setThemePref,
  sidebarCollapsed,
} from "../lib/prefs.ts";
import { shortcut } from "../lib/shortcut.ts";
import type { AppModel } from "./context.ts";

/** Everything the command palette offers right now. */
export function commandItems(app: AppModel): CommandPaletteItem[] {
  const {
    activeSession,
    activeSessions,
    historySearchAvailable,
    leaveSettings,
    openHistorySearch,
    openSettings,
    selectSession,
    newSession,
    sessionActions,
    showInspectorTab,
    view,
  } = app;
  const items: CommandPaletteItem[] = [
    {
      id: "new-session",
      category: t("Actions"),
      label: t("New session"),
      hint: shortcut("Ctrl+Shift+O"),
      keywords: "new create session",
      onSelect: () => leaveSettings(newSession.openDialog),
    },
    {
      id: "fork-session",
      category: t("Actions"),
      label: t("Fork from here"),
      hint: t("Keeps the prompt cache"),
      keywords: "fork branch session",
      onSelect: () => leaveSettings(() => void sessionActions.fork(undefined, t("this point"))),
    },
    {
      id: "toggle-sidebar",
      category: t("Actions"),
      label: sidebarCollapsed() ? t("Show the list of sessions") : t("Hide the list of sessions"),
      hint: shortcut("Ctrl+B"),
      keywords: "sidebar left",
      onSelect: () => setSidebarCollapsed(!sidebarCollapsed()),
    },
    {
      id: "open-settings",
      category: t("Actions"),
      label: view() === "settings" ? t("Go to the conversation") : t("Open the settings"),
      hint: t("Models, providers, automation, MCP"),
      keywords: "settings config",
      onSelect: () => (view() === "settings" ? leaveSettings() : openSettings()),
    },
    {
      id: "tab-diff",
      category: t("Inspector"),
      label: t("Changed files and going back"),
      keywords: "inspector diff revert blake3",
      onSelect: () => showInspectorTab("diff"),
    },
    {
      id: "tab-context",
      category: t("Inspector"),
      label: t("What the context holds, and the cache"),
      keywords: "inspector context cache window health",
      onSelect: () => showInspectorTab("context"),
    },
    {
      id: "tab-jobs",
      category: t("Inspector"),
      label: t("Background jobs and services"),
      keywords: "inspector jobs daemon",
      onSelect: () => showInspectorTab("jobs"),
    },
    {
      id: "tab-agents",
      category: t("Inspector"),
      label: t("Subagents and teams"),
      keywords: "inspector subagent team agents",
      onSelect: () => showInspectorTab("agents"),
    },
    {
      id: "tab-ledger",
      category: t("Inspector"),
      label: t("Ledger and pinned rules"),
      keywords: "inspector ledger pin note tower",
      onSelect: () => showInspectorTab("ledger"),
    },
    {
      id: "tab-auto",
      category: t("Inspector"),
      label: t("Scheduled tasks"),
      keywords: "inspector automation schedule cron interval",
      onSelect: () => showInspectorTab("auto"),
    },
    {
      id: "theme-obsidian",
      category: t("Theme"),
      label: t("Theme: Obsidian Dark"),
      hint: t("default"),
      keywords: "theme obsidian dark",
      onSelect: () => setThemePref("dark"),
    },
    {
      id: "theme-charcoal",
      category: t("Theme"),
      label: t("Theme: Charcoal Dark"),
      hint: t("warm"),
      keywords: "theme charcoal warm",
      onSelect: () => setThemePref("charcoal"),
    },
    {
      id: "theme-ivory",
      category: t("Theme"),
      label: t("Theme: Ivory Light"),
      hint: t("light"),
      keywords: "theme ivory light",
      onSelect: () => setThemePref("light"),
    },
  ];
  if (activeSession()) {
    items.splice(3, 0, {
      id: "toggle-inspector",
      category: t("Actions"),
      label: inspectorOpenPref() ? t("Hide the inspector") : t("Show the inspector"),
      hint: shortcut("Ctrl+J"),
      keywords: "inspector panel right",
      onSelect: () => setInspectorOpenPref(!inspectorOpenPref()),
    });
  }
  if (historySearchAvailable()) {
    items.splice(2, 0, {
      id: "history-search",
      category: t("Actions"),
      label: t("Search all messages"),
      hint: shortcut("Ctrl+Shift+F"),
      keywords: "history search",
      onSelect: openHistorySearch,
    });
  }
  for (const s of activeSessions().slice(0, 30)) {
    items.push({
      id: `session:${s.session_id}`,
      category: t("Sessions"),
      label: s.title || t("Untitled session"),
      hint: s.workspacePath ?? s.workspaceId ?? "default",
      keywords: `${s.session_id} ${s.workspacePath ?? ""}`,
      onSelect: () => leaveSettings(() => selectSession(s)),
    });
  }
  return items;
}

export interface CommandPaletteItem {
  id: string;
  label: string;
  hint?: string;
  category: string;
  keywords?: string;
  onSelect: () => void;
}
