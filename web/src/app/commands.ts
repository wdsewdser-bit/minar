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
      category: "操作",
      label: "新建会话",
      hint: shortcut("Ctrl+Shift+O"),
      keywords: "new create session",
      onSelect: () => leaveSettings(newSession.openDialog),
    },
    {
      id: "fork-session",
      category: "操作",
      label: "从当前节点 Fork 新分支",
      hint: "保留 KV-Cache",
      keywords: "fork branch session",
      onSelect: () => leaveSettings(() => void sessionActions.fork(undefined, "当前节点")),
    },
    {
      id: "toggle-sidebar",
      category: "操作",
      label: sidebarCollapsed() ? "展开左侧会话栏" : "收起左侧会话栏",
      hint: shortcut("Ctrl+B"),
      keywords: "sidebar left",
      onSelect: () => setSidebarCollapsed(!sidebarCollapsed()),
    },
    {
      id: "toggle-inspector",
      category: "操作",
      label: inspectorOpenPref() ? "收起右侧检查器" : "展开右侧工作台检查器",
      hint: shortcut("Ctrl+J"),
      keywords: "inspector panel right",
      onSelect: () => setInspectorOpenPref(!inspectorOpenPref()),
    },
    {
      id: "open-settings",
      category: "操作",
      label: view() === "settings" ? "返回对话工作台" : "打开设置中心",
      hint: "模型/供应商/自动化/MCP",
      keywords: "settings config",
      onSelect: () => (view() === "settings" ? leaveSettings() : openSettings()),
    },
    {
      id: "tab-diff",
      category: "检查器",
      label: "文件变更 & 三向回退预览",
      hint: "Inspector · Diff",
      keywords: "diff revert blake3",
      onSelect: () => showInspectorTab("diff"),
    },
    {
      id: "tab-context",
      category: "检查器",
      label: "上下文构成 & 缓存守卫",
      hint: "Inspector · Context",
      keywords: "context cache window health",
      onSelect: () => showInspectorTab("context"),
    },
    {
      id: "tab-jobs",
      category: "检查器",
      label: "后台作业 & 守护进程",
      hint: "Inspector · Jobs",
      keywords: "jobs daemon",
      onSelect: () => showInspectorTab("jobs"),
    },
    {
      id: "tab-agents",
      category: "检查器",
      label: "子代理与团队树",
      hint: "Inspector · Agents",
      keywords: "subagent team agents",
      onSelect: () => showInspectorTab("agents"),
    },
    {
      id: "tab-ledger",
      category: "检查器",
      label: "记忆账本 & Pin 约束",
      hint: "Inspector · Ledger",
      keywords: "ledger pin note tower",
      onSelect: () => showInspectorTab("ledger"),
    },
    {
      id: "tab-auto",
      category: "检查器",
      label: "定时自动化任务",
      hint: "Inspector · Auto",
      keywords: "automation schedule cron interval",
      onSelect: () => showInspectorTab("auto"),
    },
    {
      id: "theme-obsidian",
      category: "主题",
      label: "切换主题：曜石暗 (Obsidian Dark)",
      hint: "默认",
      keywords: "theme obsidian dark",
      onSelect: () => setThemePref("dark"),
    },
    {
      id: "theme-charcoal",
      category: "主题",
      label: "切换主题：暖炭暗 (Charcoal Dark)",
      hint: "暖炭",
      keywords: "theme charcoal warm",
      onSelect: () => setThemePref("charcoal"),
    },
    {
      id: "theme-ivory",
      category: "主题",
      label: "切换主题：纸白亮 (Ivory Light)",
      hint: "浅色",
      keywords: "theme ivory light",
      onSelect: () => setThemePref("light"),
    },
  ];
  if (historySearchAvailable()) {
    items.splice(2, 0, {
      id: "history-search",
      category: "操作",
      label: "全局历史消息搜索",
      hint: shortcut("Ctrl+Shift+F"),
      keywords: "history search",
      onSelect: openHistorySearch,
    });
  }
  for (const s of activeSessions().slice(0, 30)) {
    items.push({
      id: `session:${s.session_id}`,
      category: "会话",
      label: s.title || "未命名会话",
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
  category: "操作" | "检查器" | "会话" | "主题";
  keywords?: string;
  onSelect: () => void;
}
