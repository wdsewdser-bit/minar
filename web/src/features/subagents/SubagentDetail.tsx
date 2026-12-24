import { createMemo, createSignal, createUniqueId, For, type JSX, onCleanup, onMount, Show } from "solid-js";
import { Tabs } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { errorText } from "../../lib/errors.ts";
import { formatSubagentDuration } from "../../lib/format/time.ts";
import { stateLabel, stateMark } from "../../lib/labels.ts";
import type { SubagentItem } from "../../types.ts";
import { LedgerTasks } from "../ledger/LedgerTasks.tsx";
import { ledgerTaskActive } from "../ledger/ledgerGroups.ts";
import { buildLedgerModel } from "../ledger/ledgerView.ts";
import { ToolActivity } from "../timeline/ToolActivity.tsx";
import { ToolContentReader } from "../timeline/toolContext.ts";
import { ChildProcess, childProcessCounts } from "./ChildProcess.tsx";
import { ChildTaskText } from "./ChildTaskText.tsx";
import type { ChildTab } from "./childScroll.ts";
import { buildChildSessionView, type ChildViewState } from "./childView.ts";
import { DeliverNote } from "./DeliverNote.tsx";
import { StateBadge } from "./StateBadge.tsx";
import { modelText, subagentDisplayState, subagentFailureText, triggerTag } from "./subagents.ts";

export function SubagentDetail(props: {
  view: ChildViewState;
  item?: SubagentItem;
  tab: ChildTab;
  now: number;
  onTab: (tab: ChildTab) => void;
  onScroll: () => void;
  showLatest: boolean;
  onLatest: () => void;
  /** 没有列表垫在下面时给一个去列表的入口 / Offered when no list sits underneath. */
  onShowAll?: () => void;
  readTool?: (sessionId: string, seq: string) => Promise<void>;
  readMessage?: (sessionId: string, messageId: string) => Promise<void>;
  footer: (running: boolean) => JSX.Element;
}) {
  const data = createMemo(() => buildChildSessionView(props.view.events));
  const earlierRounds = createMemo(() => new Map(data().earlier.map((round) => [round.lastSeq, round])));
  const earlierKeys = createMemo(() => [...earlierRounds().keys()]);
  const [reads, setReads] = createSignal<Record<string, string | true | undefined>>({});
  const load = async (messageId: string) => {
    if (!props.readMessage || reads()[messageId] === true) return;
    setReads((prev) => ({ ...prev, [messageId]: true }));
    try {
      await props.readMessage(props.view.id, messageId);
      setReads((prev) => ({ ...prev, [messageId]: undefined }));
    } catch (e) {
      setReads((prev) => ({ ...prev, [messageId]: errorText(e) }));
    }
  };
  const fullTextAction = (messageId: string) => (
    <>
      <span class="muted">正文可能不完整。</span>{" "}
      <Show when={props.readMessage}>
        <button
          type="button"
          class="btn-secondary btn-sm"
          disabled={reads()[messageId] === true}
          onClick={() => void load(messageId)}
        >
          {reads()[messageId] === true ? "正在加载…" : reads()[messageId] ? "重试加载完整正文" : "加载完整正文"}
        </button>
      </Show>
      <Show when={typeof reads()[messageId] === "string"}>
        <p class="inline-alert" role="alert">
          正文加载失败：{reads()[messageId]}
        </p>
      </Show>
    </>
  );
  // 续用时父会话可能先看到运行状态，子会话新事件还没写入 / A resumed run can show in the parent before its first child event.
  const status = () =>
    props.item
      ? subagentDisplayState(props.item)
      : data().finished
        ? data().terminalStatus === "succeeded"
          ? "completed"
          : (data().terminalStatus ?? "failed")
        : "running";
  const running = () => status() === "running";
  const failure = () =>
    status() === "failed" || status() === "interrupted" || status() === "paused"
      ? subagentFailureText(props.item)
      : undefined;
  const ledger = createMemo(() =>
    buildLedgerModel([...data().earlier.flatMap((round) => round.notes), ...data().notes]),
  );
  const taskCount = () => ledger().open.length + ledger().closed.length;
  const activeTask = () => ledger().open.find((card) => ledgerTaskActive(card.status));
  const latestReport = () => data().latestReport ?? props.item?.latest_report;
  const duration = () => (props.item ? formatSubagentDuration(props.item, props.now) : "");
  const tab = () => props.tab;
  const [reportOpen, setReportOpen] = createSignal(false);
  const id = createUniqueId();
  let head!: HTMLDivElement;
  let scroller!: HTMLDivElement;
  onMount(() => {
    scroller.addEventListener("scroll", props.onScroll, { passive: true });
    onCleanup(() => scroller.removeEventListener("scroll", props.onScroll));
  });
  function focusTab(next: ChildTab) {
    props.onTab(next);
    head.querySelector<HTMLElement>(`#${CSS.escape(id + "-" + next)}`)?.focus({ preventScroll: true });
  }
  return (
    <>
      <div class="panel-sub child-session-head" ref={head}>
        <div class="agent-facts">
          <StateBadge state={status()} spin={running() && !props.view.loading && !props.view.error} />
          <Show when={duration()}>
            <span class="subagent-dur">{duration()}</span>
          </Show>
          <Show when={data().modelLabel ?? (props.item && modelText(props.item))}>
            {(model) => (
              <span class="subagent-model mono" title={model()}>
                {model()}
              </span>
            )}
          </Show>
          <Show when={props.item?.readonly}>
            <span class="subagent-tag">只读</span>
          </Show>
          <Show when={props.item && triggerTag(props.item)}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
          <Show when={props.view.loadingMore}>
            <span class="cs-loading muted" title="正在补载更早内容…">
              补载中
            </span>
          </Show>
        </div>
        <Show when={props.item?.task_summary}>
          {(summary) => (
            <p class="agent-summary" title={summary()}>
              {summary()}
            </p>
          )}
        </Show>
        <Show when={failure()}>
          {(reason) => (
            <p class="subagent-fail" role="note">
              失败原因：{reason()}
            </p>
          )}
        </Show>
        <Show when={status() === "pending_delivery"}>
          <DeliverNote />
        </Show>
        <Show
          when={running()}
          fallback={
            <Show when={activeTask()}>
              {(task) => {
                const text = () =>
                  "进行中 · " +
                  task().title +
                  (task().latest.entry?.next_step ? " — 下一步：" + task().latest.entry?.next_step : "");
                return (
                  <button type="button" class="child-session-now" title={text()} onClick={() => focusTab("ledger")}>
                    {text()}
                  </button>
                );
              }}
            </Show>
          }
        >
          <Show when={latestReport()}>
            {(report) => (
              <button
                type="button"
                class="child-session-now is-report"
                classList={{ open: reportOpen() }}
                aria-label="最新汇报"
                aria-expanded={reportOpen()}
                title={report().text}
                onClick={() => setReportOpen((v) => !v)}
              >
                <span class="flow-report-dot" aria-hidden="true" />
                <span>{report().text}</span>
              </button>
            )}
          </Show>
        </Show>
        <div class="agent-tabs-row">
          <Tabs
            label="子代理会话详情"
            class="cs-tabs"
            options={["log", "ledger"]}
            value={tab()}
            onChange={props.onTab}
            attrs={(name) => ({ id: `${id}-${name}`, "aria-controls": `${id}-${name}-panel` })}
          >
            {(name) => (name === "log" ? "记录" : `账本 ${taskCount()}`)}
          </Tabs>
          <span class="spacer" />
          <Show when={props.onShowAll}>
            <button type="button" class="btn-ghost btn-sm agent-all" onClick={() => props.onShowAll?.()}>
              全部子代理
              <Icon name="chevron" size={13} />
            </button>
          </Show>
        </div>
      </div>
      <div class="panel-scroll agent-scroll" data-agent-scroll ref={scroller}>
        <Show when={!props.view.loading} fallback={<p class="muted">正在读取…</p>}>
          <Show
            when={!(props.view.error && !props.view.events.length)}
            fallback={<p role="alert">{props.view.error}</p>}
          >
            <Show when={props.view.error}>
              <p class="inline-alert" role="alert">
                更早的内容没有读完（{props.view.error}）。下面是已读到的部分，点“刷新”重试。
              </p>
            </Show>
            <div id={id + "-log-panel"} role="tabpanel" aria-labelledby={id + "-log"} hidden={tab() !== "log"}>
              <div class="child-session-view">
                <ToolContentReader.Provider value={props.readTool}>
                  <For each={earlierKeys()}>
                    {(key, index) => {
                      const round = () => earlierRounds().get(key)!;
                      // A round without an end was cut off.
                      const outcome = () => round().terminalStatus ?? "failed";
                      return (
                        <details class="fold act cs-earlier">
                          <summary>
                            <span class={"act-dot is-" + stateMark(outcome())} aria-hidden="true" />
                            <span class="k">第 {index() + 1} 轮</span>
                            <span class="s">
                              {stateLabel(outcome())} · {childProcessCounts(round()).count} 次工具
                            </span>
                            <span class="chev" aria-hidden="true" />
                          </summary>
                          <Show when={round().taskText}>
                            <ChildTaskText text={round().taskText} earlier />
                          </Show>
                          <Show when={round().toolEvents.length}>
                            <ToolActivity events={round().toolEvents} />
                          </Show>
                          <Show when={round().assistantText || round().deferredAssistantId}>
                            <div class="cs-result">
                              <Markdown text={round().assistantText} />
                              <Show when={round().deferredAssistantId}>{(id) => fullTextAction(id())}</Show>
                            </div>
                          </Show>
                        </details>
                      );
                    }}
                  </For>
                  <Show when={data().taskText ? data().earlier.length + 1 : undefined} keyed>
                    <section class="cs-task">
                      <strong>任务</strong>
                      <ChildTaskText text={data().taskText} />
                    </section>
                  </Show>
                  <Show when={data().toolEvents.length || data().reasoningText || data().reasoningDeferred}>
                    <Show when={data().earlier.length + 1} keyed>
                      {(round) => (
                        <ChildProcess
                          round={data()}
                          running={running()}
                          foldId={`child-think:${props.view.id}:${round}`}
                        />
                      )}
                    </Show>
                  </Show>
                </ToolContentReader.Provider>
                <Show when={data().assistantText || data().deferredAssistantId}>
                  <section class="cs-result">
                    <strong class="cs-result-title">{running() ? "正在输出" : "子代理结论"}</strong>
                    <Markdown text={data().assistantText} />
                    <Show when={data().deferredAssistantId}>{(id) => fullTextAction(id())}</Show>
                  </section>
                </Show>
                <Show when={data().terminalReason}>
                  <div class="inline-alert" role="alert">
                    <Icon name="alert" size={15} />
                    <div>{data().terminalReason}</div>
                  </div>
                </Show>
                <Show
                  when={
                    !data().earlier.length &&
                    !data().taskText &&
                    !data().toolEvents.length &&
                    !data().reasoningText &&
                    !data().reasoningDeferred &&
                    !data().assistantText &&
                    !data().deferredAssistantId &&
                    !data().terminalReason
                  }
                >
                  <p class="muted">{running() ? "等待子代理产生输出…" : "暂无已保存内容。"}</p>
                </Show>
              </div>
            </div>
            <div id={id + "-ledger-panel"} role="tabpanel" aria-labelledby={id + "-ledger"} hidden={tab() !== "ledger"}>
              <div class="cs-ledger ledger">
                <LedgerTasks model={ledger()} foldPrefix={"child-ledger:" + props.view.id} emptyText="暂无账本记录。" />
              </div>
            </div>
          </Show>
        </Show>
      </div>
      <div class="panel-foot">
        <Show when={tab() === "log" && props.showLatest}>
          <button type="button" class="btn-secondary btn-sm cs-latest" onClick={props.onLatest}>
            ↓ 最新进展
          </button>
        </Show>
        <span class="spacer" />
        {props.footer(running())}
      </div>
    </>
  );
}
