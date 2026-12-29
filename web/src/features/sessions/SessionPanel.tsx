import { For, Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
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

const groupText = (id: "time" | "project") => (id === "time" ? t("By time") : t("By project"));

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
              ? t("This server cannot create sessions (session.create is missing)")
              : t("New session ({key})", { key: shortcut("Ctrl+Shift+O") })
        }
        onClick={props.onCreate}
      >
        <span class="new-session-left">
          <Icon name="plus" size={14} />
          <span>{props.creating ? t("Creating a session") : t("New session")}</span>
        </span>
        <span class="kbd mono">{shortcut("Ctrl+Shift+O")}</span>
      </button>
      <Show when={props.createUnsupported}>
        <p class="hint warn-text">{t("This server cannot create sessions")}</p>
      </Show>
      <div class="side-find">
        <label class="search">
          <Icon name="search" size={15} />
          <input
            type="search"
            data-session-search
            aria-label={t("Search sessions")}
            placeholder={t("Search sessions or folders…")}
            title={t("Search sessions")}
            value={list.query()}
            onInput={(e) => list.setQuery(e.currentTarget.value)}
          />
        </label>
        <Choices
          label={t("Grouping of the sessions")}
          class="group-switch"
          options={["time", "project"]}
          value={sessionGroupPref()}
          onChange={setSessionGroupPref}
          attrs={(id) => ({ title: groupText(id) })}
        >
          {(id) => (
            <>
              <Icon name={id === "time" ? "clock" : "folder"} size={14} />
              <span class="sr-only">{groupText(id)}</span>
            </>
          )}
        </Choices>
      </div>
      <div class="side-head">
        <Show
          when={!list.archived()}
          fallback={
            <button type="button" class="archived-back" onClick={() => props.onFilter("active")}>
              <Icon name="back" size={13} />
              <span>{t("Archived")}</span>
            </button>
          }
        >
          <Choices
            label={t("Filter of the sessions")}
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
      </div>
      <div class="session-list" role="navigation" aria-label={t("List of sessions")}>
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
            <span>{t("Archived")}</span>
            <span class="count">{props.parts.archived.length}</span>
          </button>
        </Show>
      </div>
    </div>
  );
}
