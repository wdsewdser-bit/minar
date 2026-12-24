import { createMemo, For, onMount, Show } from "solid-js";
import { AgentAvatar } from "../../components/AgentAvatar.tsx";
import { Icon } from "../../components/Icon.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { formatSubagentDuration } from "../../lib/format/time.ts";
import type { DurableEvent, SubagentItem, TeamBoard } from "../../types.ts";
import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";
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

/** 返回列表时要恢复的位置 / Where to land when coming back to the list. */
export interface ListMemory {
  sessionId: string;
  scrollTop: number;
  /** 刚看过的子代理：恢复焦点 / The child just viewed, refocused on return. */
  childId?: string;
  /** 从时间线进的详情转到列表时，把那一行滚到中间 / Scroll that row into view when there was no saved position. */
}

export function SubagentListStatus(props: {
  loading: boolean;
  error?: string;
  hasItems: boolean;
  onRetry?: () => void;
}) {
  return (
    <>
      {/* 已有列表时静默刷新：插一行占位会把列表顶下去，返回时滚动位置就对不上 / Refreshing a populated list stays silent so rows don't shift. */}
      <Show when={props.loading && !props.hasItems}>
        <p class="muted" role="status">
          正在加载子代理列表…
        </p>
      </Show>
      <Show when={props.error}>
        {(error) => (
          <LoadError
            message={`列表加载失败：${error()}${props.hasItems ? "。下面只显示本地已知的子代理。" : ""}`}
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
  // 按 id 做 key：5 秒刷新换了对象也不重建行，焦点和展开状态才留得住 / Keyed by id so refreshes keep rows, focus and thumbnails.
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
    // 看过的子代理在详情期间结束了会挪进折叠组，先展开 / It may have moved into the finished group meanwhile.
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
        const task = () => item().task_summary || item().trigger_reason || item().brief || "子代理任务";
        const name = () => item().name || "子代理";
        const report = () => item().latest_report?.text;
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
                  <span class="subagent-tag">只读</span>
                </Show>
                <Show when={resumed().get(item().child_id)}>
                  <span class="subagent-tag">续跑</span>
                </Show>
                <Show when={resident()}>
                  {(phase) => <span class="subagent-tag">驻留：{residentPhaseLabel[phase()]}</span>}
                </Show>
                <Show when={triggerTag(item())}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
                <Show when={modelText(item())}>
                  <span class="subagent-model mono" title={modelText(item())}>
                    {modelText(item())}
                  </span>
                </Show>
                <Show when={openable()} fallback={<span class="muted">旧记录无独立子会话</span>}>
                  <span class="agent-open" aria-hidden="true">
                    查看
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
                    失败原因：{reason()}
                  </span>
                )}
              </Show>
            </button>
            <Show when={subagentDisplayState(item()) === "pending_delivery"}>
              <DeliverNote />
            </Show>
            <Show when={(item().latest_report?.images?.length ?? 0) > 0}>
              <div class="subagent-row-images">
                <ChatImageThumbs name={() => item().name || "子代理汇报"} images={item().latest_report?.images} grid />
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
          服务端记录了 {props.serverTotal} 个子代理，这里只拿到 {props.items.length} 个，请点“刷新”。
        </p>
      </Show>
      <Show when={!props.loading && !props.error && !props.serverTotal && props.items.length === 0}>
        <p class="muted">这个会话还没有派过子代理。</p>
      </Show>
      <Show when={props.items.length > 0}>
        <Show when={runningKeys().length > 0}>
          <h3 class="panel-section-title">运行中 · {runningKeys().length}</h3>
          <ul class="subagent-list subagent-running" aria-label="运行中的子代理">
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
              <span class="k">已结束 · {finishedKeys().length}</span>
            </summary>
            <ul class="subagent-list" aria-label="已结束的子代理">
              <For each={finishedKeys()}>{(id) => <Row id={id} finished />}</For>
            </ul>
          </details>
        </Show>
      </Show>
    </div>
  );
}
