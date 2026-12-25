import { createMemo, For, onMount, Show } from "solid-js";
import { AgentAvatar } from "../../components/AgentAvatar.tsx";
import { Icon } from "../../components/Icon.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { t } from "../../i18n/translate.ts";
import { formatSubagentDuration } from "../../lib/format/time.ts";
import type { DurableEvent, SubagentItem, TeamBoard } from "../../types.ts";
import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";
import { plainLine } from "../timeline/toolText.ts";
import { DeliverNote } from "./DeliverNote.tsx";
import { StateBadge } from "./StateBadge.tsx";
import {
  modelText,
  residentPhaseLabel,
  splitSubagents,
  subagentDisplayState,
  subagentFailureText,
  subagentKey,
  triggerTag,
} from "./subagents.ts";

/** Where to land when coming back to the list. */
export interface ListMemory {
  sessionId: string;
  scrollTop: number;
  /** The child just viewed gets the focus again. */
  childId?: string;
}

export function SubagentListStatus(props: {
  loading: boolean;
  error?: string;
  hasItems: boolean;
  onRetry?: () => void;
}) {
  return (
    <>
      {/* Refreshing a populated list stays silent so rows don't shift. */}
      <Show when={props.loading && !props.hasItems}>
        <p class="muted" role="status">
          {t("Loading the subagents…")}
        </p>
      </Show>
      <Show when={props.error}>
        {(error) => (
          <LoadError
            message={t("The list could not be loaded: {error}{rest}", {
              error: error(),
              rest: props.hasItems ? t(". Below are only the subagents that this page knows.") : "",
            })}
            busy={props.loading || !props.onRetry}
            onRetry={() => props.onRetry?.()}
          />
        )}
      </Show>
    </>
  );
}

export function SubagentList(props: {
  sessionId: string;
  board?: TeamBoard;
  events?: readonly DurableEvent[];
  items: SubagentItem[];
  loading: boolean;
  error?: string;
  serverTotal: number;
  onRetry?: () => void;
  now: number;
  doneOpen: boolean | null;
  onDoneToggle: (open: boolean) => void;
  onOpen: (item: SubagentItem) => void;
  memory: ListMemory;
}) {
  const groups = createMemo(() => splitSubagents(props.items));
  const residentPhases = createMemo(() => new Map(props.board?.cards.map((card) => [card.child, card.resident_phase])));
  const resumed = createMemo(() => {
    const byChild = new Map<string, boolean>();
    for (const event of props.events ?? []) {
      if (event.type === "subagent.started" && typeof event.data.child_id === "string") {
        byChild.set(event.data.child_id, event.data.resumed === true);
      }
    }
    return byChild;
  });
  const byKey = createMemo(() => new Map(props.items.map((item) => [subagentKey(item), item])));
  // Keyed by id so refreshes keep rows, focus and thumbnails.
  const runningKeys = createMemo(() => groups().running.map(subagentKey));
  const finishedKeys = createMemo(() => groups().finished.map(subagentKey));
  const doneOpen = () => props.doneOpen ?? groups().running.length === 0;
  let scroller!: HTMLDivElement;

  const remember = () => {
    props.memory.sessionId = props.sessionId;
    props.memory.scrollTop = scroller.scrollTop;
  };
  const open = (item: SubagentItem, finished: boolean) => {
    if (!item.child_session || !item.child_id) return;
    if (finished) props.onDoneToggle(true);
    remember();
    props.memory.childId = item.child_id;
    props.onOpen(item);
  };

  onMount(() => {
    const memory = props.memory;
    if (memory.sessionId !== props.sessionId) return;
    const { childId, scrollTop } = memory;
    memory.childId = undefined;
    // It may have moved into the finished group meanwhile.
    if (childId && finishedKeys().includes(childId)) props.onDoneToggle(true);
    scroller.scrollTop = scrollTop;
    if (!childId) return;
    requestAnimationFrame(() => {
      if (!scroller.isConnected) return;
      scroller.scrollTop = scrollTop;
      // A user who came by a tab stays on it.
      if (document.activeElement?.matches("[role=tab]")) return;
      scroller.querySelector<HTMLElement>(`[data-child="${CSS.escape(childId)}"]`)?.focus({ preventScroll: true });
    });
  });

  const Row = (rowProps: { id: string; finished: boolean }) => (
    <Show when={byKey().get(rowProps.id)}>
      {(item) => {
        const openable = () => !!item().child_session && !!item().child_id;
        const duration = () => formatSubagentDuration(item(), props.now);
        const task = () => item().task_summary || item().trigger_reason || item().brief || t("Task of the subagent");
        const name = () => item().name || t("Subagent");
        const report = () => plainLine(item().latest_report?.text ?? "");
        const resident = () => residentPhases().get(item().child_id);
        return (
          <li class="agent-item">
            <button
              type="button"
              class="subagent-row"
              data-child={item().child_id || undefined}
              disabled={!openable()}
              onClick={() => open(item(), rowProps.finished)}
            >
              <AgentAvatar name={name()} />
              <span class="subagent-row-top">
                <strong class="agent-name" title={name()}>
                  {name()}
                </strong>
                <StateBadge state={subagentDisplayState(item())} />
                <Show when={duration()}>
                  <span class="subagent-dur">{duration()}</span>
                </Show>
              </span>
              <span class="subagent-row-meta">
                <Show when={item().readonly}>
                  <span class="subagent-tag">{t("Read only")}</span>
                </Show>
                <Show when={resumed().get(item().child_id)}>
                  <span class="subagent-tag">{t("Continued")}</span>
                </Show>
                <Show when={resident()}>
                  {(phase) => (
                    <span class="subagent-tag">{t("Process: {state}", { state: residentPhaseLabel[phase()] })}</span>
                  )}
                </Show>
                <Show when={triggerTag(item())}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
                <Show when={modelText(item())}>
                  <span class="subagent-model mono" title={modelText(item())}>
                    {modelText(item())}
                  </span>
                </Show>
                <Show
                  when={openable()}
                  fallback={<span class="muted">{t("Old entry without a session of its own")}</span>}
                >
                  <span class="agent-open" aria-hidden="true">
                    {t("View")}
                    <Icon name="chevron" size={13} />
                  </span>
                </Show>
              </span>
              <span class="subagent-row-brief" title={report() ? task() + "\n" + report() : task()}>
                {report() || task()}
              </span>
              <Show when={item().state !== "running" && subagentFailureText(item())}>
                {(reason) => (
                  <span class="subagent-row-err subagent-fail" title={reason()}>
                    {t("Failed: {reason}", { reason: reason() })}
                  </span>
                )}
              </Show>
            </button>
            <Show when={subagentDisplayState(item()) === "pending_delivery"}>
              <DeliverNote />
            </Show>
            <Show when={(item().latest_report?.images?.length ?? 0) > 0}>
              <div class="subagent-row-images">
                <ChatImageThumbs
                  name={() => item().name || t("Its report")}
                  images={item().latest_report?.images}
                  grid
                />
              </div>
            </Show>
          </li>
        );
      }}
    </Show>
  );

  return (
    <div class="panel-scroll agent-list-scroll" ref={scroller} onScroll={remember}>
      <SubagentListStatus
        loading={props.loading}
        error={props.error}
        hasItems={props.items.length > 0}
        onRetry={props.onRetry}
      />
      <Show when={props.serverTotal > props.items.length}>
        <p class="muted">
          {t("The server knows {total} subagents, but only {here} arrived here. Press “Refresh”.", {
            total: props.serverTotal,
            here: props.items.length,
          })}
        </p>
      </Show>
      <Show when={!props.loading && !props.error && !props.serverTotal && props.items.length === 0}>
        <p class="muted">{t("This session has not used any subagents yet.")}</p>
      </Show>
      <Show when={props.items.length > 0}>
        <Show when={runningKeys().length > 0}>
          <h3 class="panel-section-title">{t("Running · {n}", { n: runningKeys().length })}</h3>
          <ul class="subagent-list subagent-running" aria-label={t("Running subagents")}>
            <For each={runningKeys()}>{(id) => <Row id={id} finished={false} />}</For>
          </ul>
        </Show>
        <Show when={finishedKeys().length > 0}>
          <details
            class="fold subagent-done"
            open={doneOpen()}
            onToggle={(event) => {
              if (event.currentTarget.open !== doneOpen()) props.onDoneToggle(event.currentTarget.open);
            }}
          >
            <summary>
              <span class="chev" aria-hidden="true" />
              <span class="k">{t("Ended · {n}", { n: finishedKeys().length })}</span>
            </summary>
            <ul class="subagent-list" aria-label={t("Subagents that have ended")}>
              <For each={finishedKeys()}>{(id) => <Row id={id} finished />}</For>
            </ul>
          </details>
        </Show>
      </Show>
    </div>
  );
}
