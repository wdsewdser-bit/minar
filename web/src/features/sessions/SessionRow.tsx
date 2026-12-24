import { Show } from "solid-js";
import { type MenuItem, MoreMenu } from "../../components/MoreMenu.tsx";
import { StatusDot } from "../../components/StatusDot.tsx";
import { formatExactTime, relativeTime } from "../../lib/format/time.ts";
import type { SessionView } from "../../types.ts";
import { isAutomated, projectName } from "./sessionFilter.ts";

/** Why everything that needs the server is switched off. */
export const OFFLINE_HINT = "连接已断开：已加载的会话仍可浏览，恢复连接后再操作";

const STATES = {
  attn: { dot: "s-dot attn", text: "等你批准" },
  run: { dot: "s-dot run-dot", text: "运行中" },
  idle: { dot: "s-dot", text: "" },
};

/** A session that waits for the user says so, even while it runs. */
const stateOf = (s: SessionView): keyof typeof STATES =>
  s.pendingPermissions.length > 0 ? "attn" : s.activeRunId ? "run" : "idle";

const titleOf = (s: SessionView) => s.title || "未命名会话";

export interface SessionRowActions {
  onSelect: (s: SessionView) => void;
  onArchive: (s: SessionView, archive: boolean) => void;
  onRename: (s: SessionView) => void;
  onDelete: (s: SessionView) => void;
}

interface SessionRowProps extends SessionRowActions {
  session: SessionView;
  active: boolean;
  /** Names the project in the row: when the list has no headings for it. */
  showProject: boolean;
  nowMs: number;
  offline?: boolean;
  archiving: boolean;
  deleting: boolean;
  canManage: boolean;
}

/** One session of the sidebar. */
export function SessionRow(props: SessionRowProps) {
  const state = () => stateOf(props.session);
  // One element for the state and one joined text: values that stay the same leave the page alone while a session streams.
  const facts = () =>
    [
      props.session.archived && "已归档",
      props.showProject && projectName(props.session),
      !!props.session.subagentCount && `${props.session.subagentCount} 个子代理`,
    ]
      .filter(Boolean)
      .join(" · ");
  return (
    <div class={props.active ? "session-row on" : "session-row"} data-session-id={props.session.session_id}>
      <button
        type="button"
        class="session-main"
        aria-current={props.active ? "true" : undefined}
        title={
          props.session.lastActivityAtMs ? `最近活跃：${formatExactTime(props.session.lastActivityAtMs)}` : undefined
        }
        onClick={() => props.onSelect(props.session)}
      >
        <StatusDot class={STATES[state()].dot} label={STATES[state()].text} />
        <span class="session-title">
          <Show when={isAutomated(props.session)}>
            <small class="origin-tag" title="定时自动化会话">
              自动 ·{" "}
            </small>
          </Show>
          {titleOf(props.session)}
        </span>
        <span class="session-when">{relativeTime(props.session.lastActivityAtMs, props.nowMs)}</span>
        <Show when={STATES[state()].text || facts()}>
          <span class="session-meta">
            <Show when={STATES[state()].text}>{(text) => <span class={state()}>{text()}</span>}</Show>
            {STATES[state()].text && facts() ? " · " : ""}
            {facts()}
          </span>
        </Show>
      </button>
      <MoreMenu
        ariaLabel={`会话操作：${titleOf(props.session)}`}
        triggerClass="icon-btn more-btn row-more"
        items={menuItems(props)}
      />
    </div>
  );
}

function menuItems(props: SessionRowProps): MenuItem[] {
  const s = props.session;
  const running = !!s.activeRunId;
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
      disabled: props.offline || props.archiving || (!s.archived && running),
      hint: props.offline ? OFFLINE_HINT : !s.archived && running ? "运行中的会话请先停止再归档" : undefined,
      onSelect: () => props.onArchive(s, !s.archived),
    },
  ];
  if (props.canManage)
    items.push({
      label: "删除…",
      icon: "trash",
      danger: true,
      disabled: props.offline || props.deleting || running,
      hint: props.offline ? OFFLINE_HINT : running ? "运行中的会话请先停止再删除" : undefined,
      onSelect: () => props.onDelete(s),
    });
  return items;
}
