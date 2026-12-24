import { createMemo, createSignal, For, type JSX, Show } from "solid-js";
import { type SessionGroupPref, sessionGroupPref, setSessionGroupPref } from "./prefs.ts";
import { shortcut } from "./shortcut.ts";
import { shortWorkspaceLabel } from "./state.tsx";
import { sessionSortAtMs } from "./stateCore.ts";
import { ThemeSwitcher } from "./ThemeSwitcher.tsx";
import type { SessionView } from "./types.ts";
import { Dialog, Icon, type MenuItem, MoreMenu } from "./ui.tsx";
import { activityGroup, filterSessions, relativeTime, type SessionFilter } from "./uiCore.ts";

export interface SessionPanelProps {
  parts: { active: SessionView[]; archived: SessionView[] };
  activeSessionId: string | null;
  nowMs: number;
  creating: boolean;
  /** 断线：列表照常可翻，新建、改名、归档、删除这些要连接的操作禁用 / Offline: browsing works; mutations are disabled. */
  offline?: boolean;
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
 * 会话列表：新建、搜索、按时间或按项目分组；已归档收成列表末尾的一行；行内次要操作收进 ⋯ 菜单 /
 * Session list: new, search, grouping by time or project; archived sessions sit behind one row at the end.
 * 行按 session_id 渲染，流式事件更新时不重建节点，菜单不会被关掉 / Rows are keyed by id.
 */
const OFFLINE_HINT = "连接已断开：已加载的会话仍可浏览，恢复连接后再操作";
const GROUPS: readonly (readonly [SessionGroupPref, string])[] = [
  ["time", "按时间"],
  ["project", "按项目"],
];
const projectOf = (s: SessionView | undefined) =>
  s?.workspaceId && s.workspaceId !== "default" ? shortWorkspaceLabel(s.workspacePath ?? s.workspaceId) : "默认目录";

const PILL_EMPTY = {
  all: "还没有会话，点上方“新建会话”开始",
  running: "没有运行中的会话",
  attn: "没有等你批准的会话",
  auto: "没有自动化创建的会话",
};
const META_ATTN = "等你批准";
const META_RUN = "运行中";
const metaClass = (part: string) => (part === META_ATTN ? "attn" : part === META_RUN ? "run" : undefined);

export function SessionPanel(props: SessionPanelProps) {
  const [query, setQuery] = createSignal("");
  const [pillFilter, setPillFilter] = createSignal<"all" | "running" | "attn" | "auto">("all");
  const archivedView = () => props.filter === "archived";
  const runningCount = createMemo(() => props.parts.active.filter((s) => !!s.activeRunId).length);
  const attnCount = createMemo(() => props.parts.active.filter((s) => s.pendingPermissions.length > 0).length);
  const list = createMemo(() => {
    const base = filterSessions(props.parts, props.filter, query()).filter((s) => {
      if (archivedView()) return true;
      const pf = pillFilter();
      if (pf === "running") return !!s.activeRunId;
      if (pf === "attn") return s.pendingPermissions.length > 0;
      if (pf === "auto") return s.origin === "auto_makefun" || s.origin === "automation";
      return true;
    });
    if (sessionGroupPref() !== "project") return base;
    // 项目按最近活跃的会话排序，组内保持原有的时间顺序 / Projects by most recent session; time order inside.
    const order = new Map<string, number>();
    for (const s of base) if (!order.has(projectOf(s))) order.set(projectOf(s), order.size);
    return [...base].sort((x, y) => order.get(projectOf(x))! - order.get(projectOf(y))!);
  });
  const byId = createMemo(() => new Map(list().map((s) => [s.session_id, s])));
  const ids = createMemo(() => list().map((s) => s.session_id), [], {
    equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]),
  });
  const groupOf = (id: string) =>
    sessionGroupPref() === "project"
      ? projectOf(byId().get(id))
      : activityGroup(sessionSortAtMs(byId().get(id)), props.nowMs);
  const emptyText = () =>
    query().trim()
      ? `没有匹配“${query().trim()}”的会话`
      : archivedView()
        ? "没有已归档的会话"
        : PILL_EMPTY[pillFilter()];

  const menuFor = (s: SessionView): MenuItem[] => {
    const items: MenuItem[] = [
      {
        label: "重命名",
        icon: "edit",
        disabled: props.offline,
        hint: props.offline ? OFFLINE_HINT : undefined,
        onSelect: () => props.onRename(s),
      },
      {
        label: s.archived ? "取消归档" : "归档",
        icon: "archive",
        disabled: props.offline || props.archivingId === s.session_id || (!s.archived && !!s.activeRunId),
        hint: props.offline ? OFFLINE_HINT : !s.archived && s.activeRunId ? "运行中的会话请先停止再归档" : undefined,
        onSelect: () => props.onArchive(s, !s.archived),
      },
    ];
    if (props.canManage) {
      items.push({
        label: "删除…",
        icon: "trash",
        danger: true,
        disabled: props.offline || props.deleting || !!s.activeRunId,
        hint: props.offline ? OFFLINE_HINT : s.activeRunId ? "运行中的会话请先停止再删除" : undefined,
        onSelect: () => props.onDelete(s),
      });
    }
    return items;
  };
  /** 状态点：琥珀 = 等你批准，青 = 运行中，空心 = 其余 / Amber waits on you, teal is running, hollow otherwise. */
  const dot = (s: SessionView): [string, string] =>
    s.pendingPermissions.length > 0
      ? ["s-dot attn", "等你批准"]
      : s.activeRunId
        ? ["s-dot run-dot", "运行中"]
        : ["s-dot", ""];
  // 固定结构：状态一个 span，其余合成一段文本；值不变时 Solid 不动 DOM，流式期间会话对象频繁更新也不重建。
  // Fixed shape: one status span plus one joined text node, so unchanged values leave the DOM alone while streaming.
  const metaStatus = (s: SessionView) => (s.pendingPermissions.length > 0 ? META_ATTN : s.activeRunId ? META_RUN : "");
  const metaRest = (s: SessionView) => {
    const parts: string[] = [];
    if (s.archived) parts.push("已归档");
    if (sessionGroupPref() !== "project" && s.workspaceId && s.workspaceId !== "default") parts.push(projectOf(s));
    if (s.subagentCount) parts.push(`${s.subagentCount} 个子代理`);
    return parts.join(" · ");
  };

  return (
    <div class="session-panel">
      <button
        type="button"
        class="new-session"
        disabled={props.offline || props.creating || props.createUnsupported}
        title={
          props.offline
            ? OFFLINE_HINT
            : props.createUnsupported
              ? "当前服务不支持新建会话（session.create 不可用）"
              : `新建会话（${shortcut("Ctrl+Shift+O")}）`
        }
        onClick={props.onCreate}
      >
        <span class="new-session-left">
          <Icon name="plus" size={14} />
          <span>{props.creating ? "新建中…" : "新建会话"}</span>
        </span>
        <span class="kbd mono">{shortcut("Ctrl+Shift+O")}</span>
      </button>
      <Show when={props.createUnsupported}>
        <p class="hint warn-text">当前服务不支持新建会话</p>
      </Show>
      <label class="search">
        <Icon name="search" size={15} />
        <input
          type="search"
          data-session-search
          aria-label="搜索会话"
          placeholder="搜索会话、目录或分支…"
          title="搜索会话"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
      </label>
      <Show when={!archivedView()}>
        <div class="filter-strip" role="tablist" aria-label="会话筛选">
          <button
            type="button"
            role="tab"
            aria-selected={pillFilter() === "all"}
            class={`filter-pill${pillFilter() === "all" ? " active" : ""}`}
            onClick={() => setPillFilter("all")}
          >
            全部
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={pillFilter() === "running"}
            class={`filter-pill${pillFilter() === "running" ? " active" : ""}`}
            onClick={() => setPillFilter("running")}
          >
            运行{runningCount() ? ` ${runningCount()}` : ""}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={pillFilter() === "attn"}
            class={`filter-pill${pillFilter() === "attn" ? " active" : ""}`}
            onClick={() => setPillFilter("attn")}
          >
            待批{attnCount() ? ` ${attnCount()}` : ""}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={pillFilter() === "auto"}
            class={`filter-pill${pillFilter() === "auto" ? " active" : ""}`}
            onClick={() => setPillFilter("auto")}
          >
            自动
          </button>
        </div>
      </Show>
      <div class="side-head">
        <Show when={archivedView()} fallback={<span>会话</span>}>
          <button type="button" class="archived-back" onClick={() => props.onFilter("active")}>
            <Icon name="back" size={13} />
            <span>已归档</span>
          </button>
        </Show>
        <div class="segmented mini" role="radiogroup" aria-label="会话分组方式">
          <For each={GROUPS}>
            {([key, label]) => (
              <button
                type="button"
                role="radio"
                aria-checked={sessionGroupPref() === key}
                class={sessionGroupPref() === key ? "on" : ""}
                onClick={() => setSessionGroupPref(key)}
              >
                {label}
              </button>
            )}
          </For>
        </div>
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
                        title={
                          sess().lastActivityAtMs
                            ? `最近活跃：${new Date(sess().lastActivityAtMs!).toLocaleString("zh-CN")}`
                            : undefined
                        }
                        onClick={() => props.onSelect(sess())}
                      >
                        <span
                          class={dot(sess())[0]}
                          role={dot(sess())[1] ? "img" : undefined}
                          aria-label={dot(sess())[1] || undefined}
                        />
                        <span class="session-title">
                          <Show when={sess().origin === "auto_makefun" || sess().origin === "automation"}>
                            <small class="origin-tag" title="定时自动化会话">
                              自动 ·{" "}
                            </small>
                          </Show>
                          {sess().title || "未命名会话"}
                        </span>
                        <span class="session-when">{relativeTime(sess().lastActivityAtMs, props.nowMs)}</span>
                        <Show when={metaStatus(sess()) || metaRest(sess())}>
                          <span class="session-meta">
                            <Show when={metaStatus(sess())}>{(st) => <span class={metaClass(st())}>{st()}</span>}</Show>
                            {metaStatus(sess()) && metaRest(sess()) ? " · " : ""}
                            {metaRest(sess())}
                          </span>
                        </Show>
                      </button>
                      <MoreMenu
                        ariaLabel={`会话操作：${sess().title || "未命名会话"}`}
                        triggerClass="icon-btn more-btn row-more"
                        items={menuFor(sess())}
                      />
                    </div>
                  </>
                )}
              </Show>
            );
          }}
        </For>
        <Show when={!archivedView() && props.parts.archived.length > 0 && !query().trim()}>
          <button type="button" class="archived-toggle" onClick={() => props.onFilter("archived")}>
            <Icon name="archive" size={15} />
            <span>已归档</span>
            <span class="count">{props.parts.archived.length}</span>
          </button>
        </Show>
      </div>
    </div>
  );
}

/** 侧栏底部：宿主健康条、额度条、设置入口和三主题快速切换器 / Sidebar foot: health dock, quota card, Settings, and 3-theme switcher. */
export function GlobalActions(props: {
  quota?: JSX.Element;
  health?: import("./systemHealth.ts").SystemHealthInfo | null;
  onOpenHealth?: () => void;
  settingsActive?: boolean;
  onSettings: () => void;
}) {
  return (
    <nav class="global-actions" aria-label="全局">
      <Show when={props.health}>
        {(h) => (
          <button
            type="button"
            class={`health-dock severity-${h().dockSeverity}`}
            title={h().blockingReason ?? "点击在右侧检查器查看磁盘与数据库详情"}
            onClick={() => props.onOpenHealth?.()}
          >
            <span class={`health-dot ${h().dockSeverity}`} aria-hidden="true" />
            <span class="truncate mono">{h().dockSummary}</span>
          </button>
        )}
      </Show>
      {props.quota}
      <div class="foot-bar">
        <button
          type="button"
          class={props.settingsActive ? "nav-item foot-btn on" : "nav-item foot-btn"}
          aria-current={props.settingsActive ? "page" : undefined}
          onClick={props.onSettings}
        >
          <Icon name="gear" size={15} />
          <span>设置</span>
        </button>
        <ThemeSwitcher />
      </div>
    </nav>
  );
}

/** 注销当前设备：在「设置 › 设备与配对」里 / Sign this device out; lives under Settings › Devices. */
export function LogoutButton(props: { ready: boolean; onLogout: () => Promise<void> | void }) {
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
    <>
      <button
        type="button"
        class="btn-danger-ghost btn-sm"
        disabled={!props.ready}
        title={!props.ready ? "先配对或等待重新连接" : "注销并断开连接"}
        onClick={openLogout}
      >
        <Icon name="logout" size={15} />
        <span>注销这台设备</span>
      </button>
      <Show when={confirmLogout()}>
        <Dialog
          title="确认注销？"
          busy={loggingOut()}
          onClose={closeLogout}
          footer={
            <>
              <button type="button" class="btn-ghost" disabled={loggingOut()} onClick={closeLogout}>
                取消
              </button>
              <button
                type="button"
                class="btn-danger"
                disabled={!props.ready || loggingOut()}
                onClick={() => void doLogout()}
              >
                {loggingOut() ? "注销中…" : "确认注销"}
              </button>
            </>
          }
        >
          <p>注销会撤销当前设备的登录凭据并断开连接。再次使用需要重新登录或配对。</p>
          <Show when={logoutError()}>
            <p class="inline-alert" role="alert">
              {logoutError()}
            </p>
          </Show>
        </Dialog>
      </Show>
    </>
  );
}
