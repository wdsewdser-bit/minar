import { Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { isLanEntry } from "../features/auth/pairing.ts";
import { PersistentCompanion } from "../features/companion/PersistentCompanion.tsx";
import { TitleButton } from "../features/sessions/TitleButton.tsx";
import { SubagentButtons } from "../features/subagents/SubagentButtons.tsx";
import { connectionLabel } from "../lib/labels.ts";
import {
  inspectorOpenPref,
  inspectorTabPref,
  setInspectorOpenPref,
  setSidebarCollapsed,
  sidebarCollapsed,
} from "../lib/prefs.ts";
import { shortcut } from "../lib/shortcut.ts";
import { useApp } from "./context.ts";
import { StopButton } from "./StopButton.tsx";
import { titleDetails } from "./titleDetails.tsx";

/** The bar on top: where the user is, what waits for an answer, and the ways to the panels. */
export function AppHeader() {
  const app = useApp();
  const {
    activeSession,
    approvalInboxSupported,
    authSession,
    currentHostname,
    historySearchAvailable,
    inspectorData,
    leaveSettings,
    openHistorySearch,
    pendingBadge,
    pendingPermissions,
    ready,
    running,
    sessionCrud,
    setApprovalInboxOpen,
    setCmdOpen,
    setSheet,
    state,
    subagents,
    toggleSubagentList,
    view,
  } = app;
  const topTitle = () =>
    view() === "settings" ? "设置" : activeSession() ? activeSession()!.title || "未命名会话" : "Minar";
  return (
    <header class="topbar">
      <button
        type="button"
        class="icon-btn touch mobile-only"
        aria-label={view() === "settings" ? "返回对话" : "会话列表"}
        onClick={() => (view() === "settings" ? leaveSettings() : setSheet("sessions"))}
      >
        <Icon name={view() === "settings" ? "back" : "menu"} size={20} />
      </button>
      <Show when={view() === "chat" && sidebarCollapsed()}>
        <button
          type="button"
          class="icon-btn desktop-only side-expand"
          aria-label="展开侧栏"
          title={`展开侧栏（${shortcut("Ctrl+B")}）`}
          onClick={() => setSidebarCollapsed(false)}
        >
          <Icon name="sidebar" />
        </button>
      </Show>
      <span
        class={`status-dot status-${state().connection.status} mobile-only`}
        role="img"
        aria-label={`连接：${connectionLabel(state().connection.status)}`}
      />
      <Show when={view() === "chat" && activeSession()}>
        <span
          class="top-ws crumb-dir mono desktop-only"
          title={activeSession()?.workspacePath ?? activeSession()?.workspaceId}
        >
          {activeSession()?.workspacePath ?? activeSession()?.workspaceId ?? "default"}
        </span>
        <span class="crumb-sep desktop-only" aria-hidden="true">
          /
        </span>
      </Show>
      <TitleButton title={topTitle()} details={view() === "chat" ? titleDetails(app) : undefined} />
      <Show when={view() === "chat" && running()}>
        <span class="live-chip desktop-only">
          <span class="s-dot run-dot dot-live" aria-hidden="true" />
          <span>运行中</span>
        </span>
      </Show>
      <span class="spacer" />
      <Show when={ready() && approvalInboxSupported()}>
        <button
          type="button"
          class="icon-btn touch approval-inbox-trigger"
          aria-label={`跨会话待审批${pendingBadge() ? " " + pendingBadge() + " 项" : ""}`}
          title="跨会话待审批"
          onClick={() => {
            setSheet(null);
            setApprovalInboxOpen(true);
          }}
        >
          <Icon name="shield" size={18} />
          <Show when={pendingBadge()}>
            {(count) => (
              <span class="approval-badge" aria-hidden="true">
                {count()}
              </span>
            )}
          </Show>
        </button>
      </Show>
      <Show
        when={!isLanEntry(currentHostname()) && authSession()?.scopes.includes("manage") && authSession()?.csrf_token}
        keyed
      >
        {(csrf) => <PersistentCompanion csrf={csrf} />}
      </Show>
      <Show when={view() === "settings" && (running() || pendingPermissions().length > 0)}>
        <button
          type="button"
          class={`top-alert${pendingPermissions().length > 0 ? " attn" : ""}`}
          onClick={() => leaveSettings()}
        >
          <span class="s-dot" aria-hidden="true" />
          <span class="truncate">
            {pendingPermissions().length > 0 ? `${pendingPermissions().length} 项等你批准` : "会话运行中"} · 回到对话
          </span>
        </button>
        <Show when={running()}>
          <span class="desktop-only">
            <StopButton class="compact" />
          </span>
        </Show>
      </Show>
      <Show when={view() === "chat"}>
        <button
          type="button"
          class="top-pill desktop-only"
          title={`全局命令面板（${shortcut("Ctrl+K")}）`}
          onClick={() => setCmdOpen(true)}
        >
          <span>
            <span class="mono" style={{ "font-size": "11px" }}>
              {shortcut("Ctrl+K")}
            </span>{" "}
            命令
          </span>
        </button>
        <Show when={activeSession()}>
          <button
            type="button"
            class="top-pill desktop-only"
            disabled={!ready() || sessionCrud.forking()}
            title="从当前节点创建分支，共享 KV-Cache 前缀"
            onClick={() => void sessionCrud.handleForkSession(undefined, "当前节点")}
          >
            <Icon name="fork" size={13} />
            <span>{sessionCrud.forking() ? "分支中…" : "Fork"}</span>
          </button>
        </Show>
        <Show when={historySearchAvailable()}>
          <button
            type="button"
            class="icon-btn touch"
            aria-label="搜索会话历史"
            title={`搜索会话历史（${shortcut("Ctrl+Shift+F")}）`}
            aria-keyshortcuts="Control+Shift+F Meta+Shift+F"
            disabled={!ready()}
            onClick={openHistorySearch}
          >
            <Icon name="search" size={17} />
          </button>
        </Show>
        <Show when={subagents.subagentCount() > 0}>
          <SubagentButtons
            running={subagents.runningSubagents()}
            total={subagents.subagentCount()}
            active={inspectorOpenPref() && inspectorTabPref() === "agents"}
            onOpen={toggleSubagentList}
          />
        </Show>
        <button
          type="button"
          class={`top-pill desktop-only insp-toggle${inspectorOpenPref() ? " active" : ""}`}
          aria-pressed={inspectorOpenPref()}
          aria-label="切换右侧工作台检查器"
          title={`工作台检查器：变更 / 上下文 / 作业 / 账本 / 自动化（${shortcut("Ctrl+J")}）`}
          onClick={() => setInspectorOpenPref(!inspectorOpenPref())}
        >
          <Show when={inspectorData.totalDiffStats().count > 0}>
            <span class="mono diff-add-num">+{inspectorData.totalDiffStats().add}</span>
            <span class="mono diff-del-num">-{inspectorData.totalDiffStats().del}</span>
          </Show>
          <Icon name="panel" size={14} />
        </button>
        <button
          type="button"
          class="icon-btn touch mobile-only"
          aria-label="会话选项"
          onClick={() => setSheet("controls")}
        >
          <Icon name="more" size={20} />
          <Show when={pendingPermissions().length > 0}>
            <span class="badge-dot" aria-hidden="true" />
          </Show>
        </button>
      </Show>
    </header>
  );
}
