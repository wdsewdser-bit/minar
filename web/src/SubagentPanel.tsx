import { For, Show, createEffect, createMemo, createSignal, createUniqueId, onCleanup, onMount, type JSX } from "solid-js";
import { ChatImageThumbs } from "./ChatImagePreview.tsx";
import { Markdown } from "./Markdown.tsx";
import { Thinking } from "./Thinking.tsx";
import { ToolActivity, ToolContentReader, firstLine, toolActivity } from "./ToolActivity.tsx";
import {
  buildChildSessionView,
  formatSubagentDuration,
  splitSubagents,
  subagentStateLabel,
  type ChildSessionViewData,
  type ChildViewState,
} from "./subagentCore.ts";
import type { SubagentItem, TeamBoard } from "./types.ts";
import { buildLedgerModel } from "./ledgerView.ts";
import { LedgerTasks } from "./Ledger.tsx";
import { isFoldOpen, ledgerTaskActive, setFoldOpen } from "./uiCore.ts";
import { Icon } from "./ui.tsx";

export type ChildTab = "log" | "ledger";

/** 详情视图自己的滚动容器 / The detail view's own scroll container. */
export function childScroller() {
  return typeof document === "undefined" ? null : document.querySelector<HTMLElement>("[data-agent-scroll]");
}

export function childNearBottom(el: HTMLElement | null) {
  return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

// Measure before rendering incoming rows, not after the scroll range has changed.
export function followChildSessionEvents(update: () => void, isCurrentLog: () => boolean, scrollBottom: () => void, showLatest: () => void) {
  const nearBottom = childNearBottom(childScroller());
  update();
  if (!isCurrentLog()) return;
  if (nearBottom) requestAnimationFrame(() => { if (isCurrentLog()) scrollBottom(); });
  else showLatest();
}

export const subagentKey = (item: SubagentItem) => item.child_id || item.call_id || "";

const modelText = (item: SubagentItem) => [item.tier, item.actual_model ?? item.model].filter(Boolean).join(" · ");
const triggerTag = (item: SubagentItem) => item.automatic ? (item.trigger === "prefetch" ? "预取" : "防滑坡") : "";

function StateBadge(props: { state: string; spin?: boolean }) {
  return <span class={`subagent-badge state-${props.state}`}>
    <Show when={props.spin ?? props.state === "running"}><span class="spinner sm" aria-hidden="true" /></Show>
    <span>{subagentStateLabel(props.state)}</span>
  </span>;
}

const RUNNING_FOLD = "running-agents";

/**
 * 输入框上方的运行中子代理汇总：收起时一行最新进展，展开逐个列出，点一行进详情 /
 * Running subagents above the composer: one latest-progress line collapsed, one row each expanded.
 */
export function RunningAgents(props: { items: SubagentItem[]; now: number; onOpen: (childId: string) => void; onShowAll: () => void }) {
  const open = () => isFoldOpen(RUNNING_FOLD);
  const byKey = createMemo(() => new Map(props.items.map((item) => [subagentKey(item), item])));
  const keys = createMemo(() => props.items.map(subagentKey));
  const name = (item: SubagentItem) => item.name || "子代理";
  /** 最近汇报过的那个 / The child that reported most recently. */
  const freshest = createMemo(() => props.items.reduce<SubagentItem | undefined>((best, item) =>
    item.latest_report?.text && (!best || (item.latest_report.at_ms ?? 0) > (best.latest_report?.at_ms ?? 0)) ? item : best, undefined));
  return <section class="agents-bar" aria-label="运行中的子代理">
    <div class="agents-bar-head">
      <button type="button" class="agents-bar-toggle" aria-expanded={open()} onClick={() => setFoldOpen(RUNNING_FOLD, !open())}>
        <span class="spinner sm" aria-hidden="true" />
        <span class="agents-bar-count">{props.items.length} 个子代理运行中</span>
        <span class="agents-bar-latest">
          <Show when={!open()}>
            <Show when={freshest()} fallback={props.items.map(name).join("、")}>
              {(item) => <><b>{name(item())}</b> {firstLine(item().latest_report?.text)}</>}
            </Show>
          </Show>
        </span>
        <Icon name={open() ? "down" : "chevron"} size={13} />
      </button>
      <button type="button" class="btn-ghost btn-sm agents-bar-all" onClick={() => props.onShowAll()}>全部</button>
    </div>
    <Show when={open()}>
      <ul class="agents-bar-list">
        <For each={keys()}>{(key) => <Show when={byKey().get(key)}>{(item) => <li>
          <button type="button" disabled={!item().child_session || !item().child_id} onClick={() => props.onOpen(item().child_id)}>
            <span class="ab-name">{name(item())}</span>
            <span class="ab-time">{formatSubagentDuration(item(), props.now)}</span>
            <span class="ab-line">{firstLine(item().latest_report?.text || item().task_summary) || "尚无汇报"}</span>
          </button>
        </li>}</Show>}</For>
      </ul>
    </Show>
  </section>;
}

/** 返回列表时要恢复的位置 / Where to land when coming back to the list. */
export interface ListMemory {
  sessionId: string;
  scrollTop: number;
  /** 刚看过的子代理：恢复焦点 / The child just viewed, refocused on return. */
  childId?: string;
  /** 从时间线进的详情转到列表时，把那一行滚到中间 / Scroll that row into view when there was no saved position. */
  reveal?: boolean;
}

const cardStateLabel = {
  running: "进行中", ready_to_verify: "待验收", needs_work: "需修改", accepted: "已验收",
} as const;

const residentPhaseLabel = {
  running: "运行中", standby: "待命", quota_paused: "额度暂停", released: "已释放",
} as const;

function TeamCards(props: { board: TeamBoard; sessionId: string }) {
  const names = createMemo(() => new Map(props.board.cards.map(card => [card.child, card.label])));
  const name = (id: string) => id === props.sessionId ? "主会话" : names().get(id) || id;
  return <section class="team-board" aria-label="Ultra 团队看板">
    <h3>团队看板 <small>{props.board.cards.length} 张卡</small></h3>
    <ul><For each={props.board.cards}>{card => <li class="team-card">
      <h4>{card.task}</h4>
      <p class="muted">负责人：{name(card.owner)} · 执行：{name(card.child)}</p>
      <p class="team-states">
        <span>作业：{card.job_state === "succeeded" ? "完成" : subagentStateLabel(card.job_state)}</span>
        <Show when={card.resident_phase}>{phase => <span>驻留：{residentPhaseLabel[phase()]}</span>}</Show>
        <strong class={'card-' + card.card_state}>验收状态：{cardStateLabel[card.card_state]}</strong>
      </p>
      <dl>
        <dt>验收条件</dt><dd>{card.acceptance.kind === "named_test"
          ? <><code>{card.acceptance.command}</code><br /><span class="muted">目录：<code>{card.acceptance.cwd}</code></span></>
          : card.acceptance.criterion || "由负责人审阅交付物"}</dd>
        <dt>产物引用</dt><dd><For each={card.artifacts} fallback={<span class="muted">暂无</span>}>{ref => <code class="team-artifact">{ref}</code>}</For></dd>
        <dt>待决问题</dt><dd><Show when={card.open_questions.length} fallback={<span class="muted">无</span>}>
          <ul><For each={card.open_questions}>{q => <li>{q.text} <span class="muted">（{name(q.asker)} 提问，{name(q.owner)} 决定）</span></li>}</For></ul>
        </Show></dd>
      </dl>
    </li>}</For></ul>
  </section>;
}

export function SubagentList(props: {
  sessionId: string;
  board?: TeamBoard;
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
    props.memory.reveal = false;
    props.onOpen(item);
  };

  onMount(() => {
    const memory = props.memory;
    if (memory.sessionId !== props.sessionId) return;
    const childId = memory.childId;
    const reveal = memory.reveal;
    // 看过的子代理在详情期间结束了会挪进折叠组，先展开 / It may have moved into the finished group meanwhile.
    if (childId && finishedKeys().includes(childId)) props.onDoneToggle(true);
    scroller.scrollTop = memory.scrollTop;
    if (!childId) return;
    const target = memory.scrollTop;
    requestAnimationFrame(() => {
      if (!scroller.isConnected) return;
      if (!reveal) scroller.scrollTop = target;
      const row = scroller.querySelector<HTMLElement>(`[data-child="${CSS.escape(childId)}"]`);
      if (!row) return;
      if (reveal) row.scrollIntoView({ block: "center" });
      row.focus({ preventScroll: true });
    });
  });

  const Row = (rowProps: { id: string; finished: boolean }) => <Show when={byKey().get(rowProps.id)}>{(item) => {
    const openable = () => !!item().child_session && !!item().child_id;
    const duration = () => formatSubagentDuration(item(), props.now);
    const task = () => item().task_summary || item().trigger_reason || item().brief || "子代理任务";
    return <li class="agent-item">
      <button
        type="button"
        class="subagent-row"
        classList={{ "is-running": item().state === "running", "is-failed": item().state === "failed" || item().state === "paused" }}
        data-child={item().child_id || undefined}
        disabled={!openable()}
        onClick={() => open(item(), rowProps.finished)}
      >
        <span class="subagent-row-top">
          <StateBadge state={item().state} />
          <strong class="agent-name">{item().name || "子代理"}</strong>
          <Show when={duration()}><span class="subagent-dur">{duration()}</span></Show>
        </span>
        <span class="subagent-row-brief">{task()}</span>
        <Show when={item().latest_report?.text}>{(text) => <span class="subagent-row-report"><span class="flow-report-dot" aria-hidden="true" /><span>{text()}</span></span>}</Show>
        <Show when={item().error}><span class="subagent-row-err">{item().error}</span></Show>
        <span class="subagent-row-meta">
          <Show when={modelText(item())}><span class="subagent-model mono">{modelText(item())}</span></Show>
          <Show when={item().readonly}><span class="subagent-tag">只读</span></Show>
          <Show when={triggerTag(item())}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
          <Show when={openable()} fallback={<span class="muted">旧记录无独立子会话</span>}><span class="agent-open" aria-hidden="true">查看<Icon name="chevron" size={13} /></span></Show>
        </span>
      </button>
      <Show when={(item().latest_report?.images?.length ?? 0) > 0}>
        <div class="subagent-row-images"><ChatImageThumbs name={() => item().name || "子代理汇报"} images={item().latest_report?.images} grid /></div>
      </Show>
    </li>;
  }}</Show>;

  return <div class="panel-scroll agent-list-scroll" ref={scroller} onScroll={remember}>
    <Show when={props.loading}><p class="muted" role="status">正在加载子代理列表…</p></Show>
    <Show when={props.error}>{(error) => <p class="inline-note" role="alert">列表加载失败：{error()}{props.items.length > 0 ? "。下面只显示本地已知的子代理。" : ""} <button type="button" class="btn-secondary btn-sm" disabled={props.loading || !props.onRetry} onClick={() => props.onRetry?.()}>重试</button></p>}</Show>
    <Show when={props.board?.cards.length}><TeamCards board={props.board!} sessionId={props.sessionId} /></Show>
    <Show when={props.serverTotal > props.items.length}><p class="muted">服务端记录了 {props.serverTotal} 个子代理，这里只拿到 {props.items.length} 个，请点“刷新”。</p></Show>
    <Show when={!props.loading && !props.error && !props.serverTotal && !props.board?.cards.length && props.items.length === 0}><p class="muted">当前会话暂无子代理记录。</p></Show>
    <Show when={props.items.length > 0}>
      <p class="subagent-summary"><span class="sum-running">运行中 {groups().running.length}</span> · 已结束 {groups().finished.length} · 共 {props.items.length}</p>
      <Show when={runningKeys().length > 0}>
        <ul class="subagent-list subagent-running" aria-label="运行中的子代理"><For each={runningKeys()}>{(id) => <Row id={id} finished={false} />}</For></ul>
      </Show>
      <Show when={finishedKeys().length > 0}>
        <details class="fold subagent-done" open={doneOpen()} onToggle={(event) => { if (event.currentTarget.open !== doneOpen()) props.onDoneToggle(event.currentTarget.open); }}>
          <summary><span class="chev" aria-hidden="true" /><span class="k">已结束 {finishedKeys().length} 个</span></summary>
          <ul class="subagent-list" aria-label="已结束的子代理"><For each={finishedKeys()}>{(id) => <Row id={id} finished />}</For></ul>
        </details>
      </Show>
    </Show>
  </div>;
}

function ChildTaskText(props: { text: string; earlier?: boolean }) {
  const [expanded, setExpanded] = createSignal(false);
  const [clipped, setClipped] = createSignal(false);
  let text!: HTMLDivElement;
  // 切到账本页签时整块隐藏，高度为 0；那时重测会把“展开全文”拿掉，切回来又冒出来把最新处顶走。
  // While the tab is hidden the box measures 0; remeasuring then would drop the expand button and shove the bottom on return.
  const measure = () => { if (!expanded() && text.clientHeight > 0) setClipped(text.scrollHeight > text.clientHeight + 1); };
  onMount(() => {
    const observer = new ResizeObserver(measure);
    observer.observe(text);
    onCleanup(() => observer.disconnect());
  });
  createEffect(() => { props.text; expanded(); queueMicrotask(measure); });
  return <>
    <div ref={text} class={props.earlier ? "cs-task-text child-session-pre" : "cs-task-text"} classList={{ clamp: !expanded() }}>{props.text}</div>
    <Show when={expanded() || clipped()}>
      <button type="button" class="cs-expand" aria-expanded={expanded()} onClick={() => setExpanded(!expanded())}>{expanded() ? "收起" : "展开全文"}</button>
    </Show>
  </>;
}

function childProcessCounts(round: ChildSessionViewData) {
  const tools = toolActivity(round.toolEvents);
  return {
    count: tools.length,
    failed: tools.filter((tool) => tool.state === "failed").length,
    running: tools.filter((tool) => tool.state === "running").length,
  };
}

function ChildProcess(props: { round: ChildSessionViewData; running: boolean; foldId: string }) {
  const counts = createMemo(() => childProcessCounts(props.round));
  const [opened, setOpened] = createSignal<boolean>();
  const isOpen = () => opened() ?? (props.running || counts().failed > 0);
  return <details class="cs-process" open={isOpen()}>
    <summary onClick={(event) => { event.preventDefault(); setOpened(!isOpen()); }}>
      过程 · {counts().count} 次工具{counts().failed ? " · " + counts().failed + " 失败" : ""}{counts().running ? " · 进行中 " + counts().running : ""}
    </summary>
    <ToolActivity events={props.round.toolEvents} />
    <Show when={props.round.reasoningText || props.round.reasoningDeferred}>
      <Thinking reasoning={props.round.reasoningText} deferred={props.round.reasoningDeferred} live={props.running} foldId={props.foldId} />
    </Show>
  </details>;
}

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
  const earlierRounds = createMemo(() => new Map(data().earlier.map(round => [round.lastSeq, round])));
  const earlierKeys = createMemo(() => [...earlierRounds().keys()]);
  const [reads, setReads] = createSignal<Record<string, string | true | undefined>>({});
  const load = async (messageId: string) => {
    if (!props.readMessage || reads()[messageId] === true) return;
    setReads(prev => ({ ...prev, [messageId]: true }));
    try {
      await props.readMessage(props.view.id, messageId);
      setReads(prev => ({ ...prev, [messageId]: undefined }));
    } catch (e) {
      setReads(prev => ({ ...prev, [messageId]: e instanceof Error ? e.message : String(e) }));
    }
  };
  const fullTextAction = (messageId: string) => <>
    <span class="muted">正文可能不完整。</span>{" "}
    <Show when={props.readMessage}><button type="button" class="btn-secondary btn-sm" disabled={reads()[messageId] === true} onClick={() => void load(messageId)}>{reads()[messageId] === true ? "正在加载…" : reads()[messageId] ? "重试加载完整正文" : "加载完整正文"}</button></Show>
    <Show when={typeof reads()[messageId] === "string"}><p class="inline-alert" role="alert">正文加载失败：{reads()[messageId]}</p></Show>
  </>;
  // 续用时父会话可能先看到运行状态，子会话新事件还没写入 / A resumed run can show in the parent before its first child event.
  const status = () => props.item?.state ?? (data().finished ? (data().terminalStatus === "succeeded" ? "completed" : data().terminalStatus ?? "failed") : "running");
  const running = () => status() === "running";
  const ledger = createMemo(() => buildLedgerModel([...data().earlier.flatMap((round) => round.notes), ...data().notes]));
  const taskCount = () => ledger().open.length + ledger().closed.length;
  const hasLedger = () => taskCount() + ledger().loose.length > 0;
  const activeTask = () => ledger().open.find((card) => ledgerTaskActive(card.status));
  const latestReport = () => data().latestReport ?? props.item?.latest_report;
  const duration = () => (props.item ? formatSubagentDuration(props.item, props.now) : "");
  const tab = () => (hasLedger() ? props.tab : "log");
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
  return <>
    <div class="panel-sub child-session-head" ref={head}>
      <div class="agent-facts">
        <StateBadge state={status()} spin={running() && !props.view.loading && !props.view.error} />
        <Show when={duration()}><span class="subagent-dur">{duration()}</span></Show>
        <Show when={data().modelLabel ?? (props.item && modelText(props.item))}>{(model) => <span class="subagent-model mono" title={model()}>{model()}</span>}</Show>
        <Show when={props.item?.readonly}><span class="subagent-tag">只读</span></Show>
        <Show when={props.item && triggerTag(props.item)}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
        <Show when={props.view.loadingMore}><span class="cs-loading muted" title="正在补载更早内容…">补载中</span></Show>
      </div>
      <Show when={props.item?.task_summary}>{(summary) => <p class="agent-summary" title={summary()}>{summary()}</p>}</Show>
      <Show when={running()} fallback={
        <Show when={activeTask()}>{(task) => {
          const text = () => "进行中 · " + task().title + (task().latest.entry?.next_step ? " — 下一步：" + task().latest.entry?.next_step : "");
          return <button type="button" class="child-session-now" title={text()} onClick={() => focusTab("ledger")}>{text()}</button>;
        }}</Show>
      }>
        <Show when={latestReport()}>{(report) =>
          <button type="button" class="child-session-now is-report" classList={{ open: reportOpen() }} aria-label="最新汇报" aria-expanded={reportOpen()} title={report().text} onClick={() => setReportOpen((v) => !v)}>
            <span class="flow-report-dot" aria-hidden="true" /><span>{report().text}</span>
          </button>}
        </Show>
      </Show>
      <div class="agent-tabs-row">
        <Show when={hasLedger()}>
          <div class="cs-tabs" role="tablist" aria-label="子代理会话详情" onKeyDown={(event) => {
            if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
            event.preventDefault();
            focusTab(event.key === "Home" ? "log" : event.key === "End" ? "ledger" : tab() === "log" ? "ledger" : "log");
          }}>
            <button type="button" role="tab" id={id + "-log"} aria-selected={tab() === "log"} aria-controls={id + "-log-panel"} tabIndex={tab() === "log" ? 0 : -1} onClick={() => props.onTab("log")}>记录</button>
            <button type="button" role="tab" id={id + "-ledger"} aria-selected={tab() === "ledger"} aria-controls={id + "-ledger-panel"} tabIndex={tab() === "ledger" ? 0 : -1} onClick={() => props.onTab("ledger")}>账本 {taskCount()}</button>
          </div>
        </Show>
        <span class="spacer" />
        <Show when={props.onShowAll}><button type="button" class="btn-ghost btn-sm agent-all" onClick={() => props.onShowAll?.()}>全部子代理<Icon name="chevron" size={13} /></button></Show>
      </div>
    </div>
    <div class="panel-scroll agent-scroll" data-agent-scroll ref={scroller}>
      <Show when={!props.view.loading} fallback={<p class="muted">正在读取…</p>}>
        <Show when={!(props.view.error && !props.view.events.length)} fallback={<p role="alert">{props.view.error}</p>}>
          <Show when={props.view.error}><p class="inline-alert" role="alert">更早的内容没有读完（{props.view.error}）。下面是已读到的部分，点“刷新”重试。</p></Show>
          <div id={id + "-log-panel"} role={hasLedger() ? "tabpanel" : undefined} aria-labelledby={hasLedger() ? id + "-log" : undefined} hidden={tab() !== "log"}>
            <div class="child-session-view">
              <ToolContentReader.Provider value={props.readTool}>
                <For each={earlierKeys()}>{(key, index) => {
                  const round = () => earlierRounds().get(key)!;
                  return <details class="cs-earlier">
                    <summary>第 {index() + 1} 轮 · {subagentStateLabel(round().terminalStatus === "succeeded" ? "completed" : round().terminalStatus ?? "failed")} · {childProcessCounts(round()).count} 次工具</summary>
                    <Show when={round().taskText}><ChildTaskText text={round().taskText} earlier /></Show>
                    <Show when={round().toolEvents.length}><ToolActivity events={round().toolEvents} /></Show>
                    <Show when={round().assistantText || round().deferredAssistantId}><div class="cs-result"><Markdown text={round().assistantText} /><Show when={round().deferredAssistantId}>{id => fullTextAction(id())}</Show></div></Show>
                  </details>;
                }}</For>
                <Show when={data().taskText ? data().earlier.length + 1 : undefined} keyed>
                  <section class="cs-task"><strong>任务</strong><ChildTaskText text={data().taskText} /></section>
                </Show>
                <Show when={data().toolEvents.length || data().reasoningText || data().reasoningDeferred}>
                  <Show when={data().earlier.length + 1} keyed>{(round) =>
                    <ChildProcess round={data()} running={running()} foldId={`child-think:${props.view.id}:${round}`} />
                  }</Show>
                </Show>
              </ToolContentReader.Provider>
              <Show when={data().assistantText || data().deferredAssistantId}>
                <section class="cs-result"><strong class="cs-result-title">{running() ? "正在输出" : "子代理结论"}</strong><Markdown text={data().assistantText} /><Show when={data().deferredAssistantId}>{id => fullTextAction(id())}</Show></section>
              </Show>
              <Show when={data().terminalReason}>
                <div class="inline-alert" role="alert"><Icon name="alert" size={15} /><div>{data().terminalReason}</div></div>
              </Show>
              <Show when={!data().earlier.length && !data().taskText && !data().toolEvents.length && !data().reasoningText && !data().reasoningDeferred && !data().assistantText && !data().deferredAssistantId && !data().terminalReason}>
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
        <button type="button" class="btn-secondary btn-sm cs-latest" onClick={props.onLatest}>↓ 最新进展</button>
      </Show>
      <span class="spacer" />
      {props.footer(running())}
    </div>
  </>;
}
