import { For, Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { sessionGroupPref, setSessionGroupPref } from "../../lib/prefs.ts";
import { shortcut } from "../../lib/shortcut.ts";
import { createSessionList, PILL_IDS, type SessionListSource } from "./createSessionList.ts";
import { OFFLINE_HINT, SessionRow, type SessionRowActions } from "./SessionRow.tsx";
import type { SessionFilter } from "./sessionFilter.ts";

export interface SessionPanelProps extends SessionListSource, SessionRowActions {
  activeSessionId: string | null;
  creating: boolean;
  /** The list can still be read, but nothing can be changed. */
  offline?: boolean;
  createUnsupported: boolean;
  canManage: boolean;
  archivingId: string | null;
  deleting: boolean;
  onFilter: (f: SessionFilter) => void;
  onCreate: () => void;
}

/** The list of sessions: new, search, grouping by time or project; the archived ones sit behind one row at the end. */
export function SessionPanel(props: SessionPanelProps) {
  const list = createSessionList(props);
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
          value={list.query()}
          onInput={(e) => list.setQuery(e.currentTarget.value)}
        />
      </label>
      <Show when={!list.archived()}>
        <Choices
          label="会话筛选"
          class="filter-strip"
          optionClass="filter-pill"
          onClass="active"
          options={PILL_IDS}
          value={list.pill()}
          onChange={list.setPill}
        >
          {(id) => list.pillText(id)}
        </Choices>
      </Show>
      <div class="side-head">
        <Show when={list.archived()} fallback={<span>会话</span>}>
          <button type="button" class="archived-back" onClick={() => props.onFilter("active")}>
            <Icon name="back" size={13} />
            <span>已归档</span>
          </button>
        </Show>
        <Choices
          label="会话分组方式"
          class="segmented mini"
          options={["time", "project"]}
          value={sessionGroupPref()}
          onChange={setSessionGroupPref}
        >
          {(id) => (id === "time" ? "按时间" : "按项目")}
        </Choices>
      </div>
      <div class="session-list" role="navigation" aria-label="会话列表">
        <For each={list.ids()} fallback={<p class="empty-hint">{list.emptyText()}</p>}>
          {(id, i) => (
            <Show when={list.session(id)}>
              {(session) => (
                <>
                  <Show when={list.heading(id, i())}>{(text) => <div class="group-label">{text()}</div>}</Show>
                  <SessionRow
                    session={session()}
                    active={id === props.activeSessionId}
                    showProject={!list.grouped()}
                    nowMs={props.nowMs}
                    offline={props.offline}
                    archiving={props.archivingId === id}
                    deleting={props.deleting}
                    canManage={props.canManage}
                    onSelect={props.onSelect}
                    onArchive={props.onArchive}
                    onRename={props.onRename}
                    onDelete={props.onDelete}
                  />
                </>
              )}
            </Show>
          )}
        </For>
        <Show when={!list.archived() && props.parts.archived.length > 0 && !list.query().trim()}>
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
