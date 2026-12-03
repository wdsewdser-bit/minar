import { For, Show, createMemo, createSignal } from "solid-js";
import { shortWorkspaceLabel } from "./state.tsx";
import type { SessionView } from "./types.ts";
import { activityGroup, filterSessions, relativeTime, type SessionFilter } from "./uiCore.ts";
import { Dialog, Icon, MoreMenu, type MenuItem } from "./ui.tsx";

export interface SessionPanelProps {
  parts: { active: SessionView[]; archived: SessionView[] };
  activeSessionId: string | null;
  nowMs: number;
  creating: boolean;
  createUnsupported: boolean;
  canManage: boolean;
  archivingId: string | null;
  deleting: boolean;
  filter: SessionFilter;
  onFilter: (f: SessionFilter) => void;
  onCreate: () => void;
  onSelect: (s: SessionView) => void;
  onArchive: (s: SessionView, archive: boolean) => void;
  onRename: (s: SessionView) => void;
  onDelete: (s: SessionView) => void;
}

/**
 * 会话列表：新建、搜索、未归档 / 已归档 / 全部筛选，行内次要操作收进 ⋯ 菜单 /
 * Session list with search, archive filter and a per-row ⋯ menu.
 * 行按 session_id 渲染，流式事件更新时不重建节点，菜单不会被关掉 / Rows are keyed by id.
 */
// 静态列表：会话列表每次更新时筛选按钮不重建，只更新计数文字。
// Static list: a session-list update refreshes the counts, not the filter buttons themselves.
const FILTERS: readonly (readonly [SessionFilter, string])[] = [["active", "未归档"], ["archived", "已归档"], ["all", "全部"]];

export function SessionPanel(props: SessionPanelProps) {
  const [query, setQuery] = createSignal("");
  const filterCount = (key: SessionFilter) =>
    key === "active" ? props.parts.active.length : key === "archived" ? props.parts.archived.length : props.parts.active.length + props.parts.archived.length;
  const list = createMemo(() => filterSessions(props.parts, props.filter, query()));
  const byId = createMemo(() => new Map(list().map((s) => [s.session_id, s])));
  const ids = createMemo(() => list().map((s) => s.session_id), [], { equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]) });
  const groupOf = (id: string) => activityGroup(byId().get(id)?.lastActivityAtMs, props.nowMs);
  const emptyText = () =>
    query().trim() ? `没有匹配“${query().trim()}”的会话` : props.filter === "archived" ? "暂无已归档会话" : props.filter === "active" ? "暂无会话，点上方“新建会话”开始" : "暂无会话";

  const menuFor = (s: SessionView): MenuItem[] => {
    const items: MenuItem[] = [
      { label: "重命名", icon: "edit", onSelect: () => props.onRename(s) },
      {
        label: s.archived ? "取消归档" : "归档",
        icon: "archive",
        disabled: props.archivingId === s.session_id || (!s.archived && !!s.activeRunId),
        hint: !s.archived && s.activeRunId ? "运行中的会话请先停止再归档" : undefined,
        onSelect: () => props.onArchive(s, !s.archived),
      },
    ];
    if (props.canManage) {
      items.push({
        label: "删除…",
        icon: "trash",
        danger: true,
        disabled: props.deleting || !!s.activeRunId,
        hint: s.activeRunId ? "运行中的会话请先停止再删除" : undefined,
        onSelect: () => props.onDelete(s),
      });
    }
    return items;
  };

  return (
    <div class="session-panel">
      <button
        type="button"
        class="new-session"
        disabled={props.creating || props.createUnsupported}
        title={props.createUnsupported ? "当前服务不支持新建会话（session.create 不可用）" : "新建会话"}
        onClick={props.onCreate}
      >
        <Icon name="plus" />
        <span>{props.creating ? "新建中…" : "新建会话"}</span>
      </button>
      <Show when={props.createUnsupported}><p class="hint warn-text">当前服务不支持新建会话</p></Show>
      <label class="search">
        <Icon name="search" size={15} />
        <input type="search" aria-label="搜索会话" placeholder="搜索标题或目录" value={query()} onInput={(e) => setQuery(e.currentTarget.value)} />
      </label>
      <div class="filters" role="tablist" aria-label="会话筛选">
        <For each={FILTERS}>
          {([key, label]) => (
            <button type="button" role="tab" aria-selected={props.filter === key} class={props.filter === key ? "chip on" : "chip"} onClick={() => props.onFilter(key)}>
              {label} <span class="count">{filterCount(key)}</span>
            </button>
          )}
        </For>
      </div>
      <div class="session-list" role="navigation" aria-label="会话列表">
        <For each={ids()} fallback={<p class="empty-hint">{emptyText()}</p>}>
          {(id, i) => {
            const s = () => byId().get(id);
            return (
              <Show when={s()}>
                {(sess) => (
                  <>
                    <Show when={i() === 0 || groupOf(ids()[i() - 1]) !== groupOf(id)}>
                      <div class="group-label">{groupOf(id)}</div>
                    </Show>
                    <div class={id === props.activeSessionId ? "session-row on" : "session-row"} data-session-id={id}>
                      <button
                        type="button"
                        class="session-main"
                        aria-current={id === props.activeSessionId ? "true" : undefined}
                        title={sess().lastActivityAtMs ? `最近活跃：${new Date(sess().lastActivityAtMs!).toLocaleString("zh-CN")}` : undefined}
                        onClick={() => props.onSelect(sess())}
                      >
                        <span class="session-title">
                          <Show when={sess().activeRunId}><span class="run-dot" aria-label="运行中" /></Show>
                          {sess().title || "未命名会话"}
                        </span>
                        <span class="session-meta">
                          {sess().active_tier}
                          {sess().activeRunId ? " · 运行中" : ""}
                          {sess().archived ? " · 已归档" : ""}
                          {sess().workspaceId && sess().workspaceId !== "default" ? ` · ${shortWorkspaceLabel(sess().workspacePath ?? sess().workspaceId!)}` : ""}
                          {sess().lastActivityAtMs ? ` · ${relativeTime(sess().lastActivityAtMs, props.nowMs)}` : ""}
                        </span>
                      </button>
                      <MoreMenu ariaLabel={`会话操作：${sess().title || "未命名会话"}`} triggerClass="icon-btn more-btn row-more" items={menuFor(sess())} />
                    </div>
                  </>
                )}
              </Show>
            );
          }}
        </For>
      </div>
    </div>
  );
}

/** 侧栏底部全局入口 / Global entries at the sidebar foot. */
export function GlobalActions(props: {
  canManage: boolean;
  hasAuth: boolean;
  ready: boolean;
  onSettings: () => void;
  onProviders: () => void;
  onPairing: () => void;
  onLogout: () => Promise<void> | void;
}) {
  const [confirmLogout, setConfirmLogout] = createSignal(false);
  const [loggingOut, setLoggingOut] = createSignal(false);
  const [logoutError, setLogoutError] = createSignal("");
  const openLogout = () => {
    setLogoutError("");
    setConfirmLogout(true);
  };
  const closeLogout = () => {
    if (loggingOut()) return;
    setLogoutError("");
    setConfirmLogout(false);
  };
  const doLogout = async () => {
    if (loggingOut()) return;
    setLoggingOut(true);
    setLogoutError("");
    try {
      await props.onLogout();
      setConfirmLogout(false);
    } catch (err) {
      setLogoutError(err instanceof Error ? err.message : "注销失败，请重试");
    } finally {
      setLoggingOut(false);
    }
  };
  return (
    <nav class="global-actions" aria-label="全局">
      <button type="button" class="nav-item" onClick={props.onSettings}><Icon name="gear" /><span>设置</span></button>
      <button type="button" class="nav-item" onClick={props.onProviders}><Icon name="server" /><span>供应商与账户</span></button>
      <Show when={props.canManage}>
        <button type="button" class="nav-item" title="手机扫码配对" onClick={props.onPairing}><Icon name="phone" /><span>手机配对</span></button>
      </Show>
      <Show when={props.hasAuth}>
        <hr class="logout-divider" />
        <button type="button" class="nav-item" disabled={!props.ready} title={!props.ready ? "先配对或等待重新连接" : "注销并断开连接"} onClick={openLogout}><Icon name="logout" /><span>注销</span></button>
        <Show when={confirmLogout()}>
          <Dialog title="确认注销？" busy={loggingOut()} onClose={closeLogout} footer={<>
            <button type="button" class="btn-ghost" disabled={loggingOut()} onClick={closeLogout}>取消</button>
            <button type="button" class="btn-danger" disabled={!props.ready || loggingOut()} onClick={() => void doLogout()}>{loggingOut() ? "注销中…" : "确认注销"}</button>
          </>}>
            <p>注销会撤销当前设备的登录凭据并断开连接。再次使用需要重新登录或配对。</p>
            <Show when={logoutError()}>
              <p class="inline-alert" role="alert">{logoutError()}</p>
            </Show>
          </Dialog>
        </Show>
      </Show>
    </nav>
  );
}
