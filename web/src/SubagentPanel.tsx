import {
  createEffect,
  createMemo,
  createSignal,
  createUniqueId,
  For,
  type JSX,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import { AgentAvatar } from "./AgentAvatar.tsx";
import { ChatImageThumbs } from "./ChatImagePreview.tsx";
import { LedgerTasks } from "./Ledger.tsx";
import { buildLedgerModel } from "./ledgerView.ts";
import { Markdown } from "./Markdown.tsx";
import {
  buildChildSessionView,
  type ChildSessionViewData,
  type ChildViewState,
  DELIVER_AFTER_TURN_HINT,
  formatSubagentDuration,
  splitSubagents,
  subagentDisplayState,
  subagentFailureText,
  subagentStateLabel,
} from "./subagentCore.ts";
import { Thinking } from "./Thinking.tsx";
import { ToolActivity, ToolContentReader, toolActivity } from "./ToolActivity.tsx";
import type { DurableEvent, SubagentItem, TeamBoard, TeamUsageBucket, TeamUsageTokens } from "./types.ts";
import { Icon } from "./ui.tsx";
import { ledgerTaskActive } from "./uiCore.ts";

export type ChildTab = "log" | "ledger";

/** 详情视图自己的滚动容器 / The detail view's own scroll container. */
export function childScroller() {
  return typeof document === "undefined" ? null : document.querySelector<HTMLElement>("[data-agent-scroll]");
}

export function childNearBottom(el: HTMLElement | null) {
  return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

// Measure before rendering incoming rows, not after the scroll range has changed.
export function followChildSessionEvents(
  update: () => void,
  isCurrentLog: () => boolean,
  scrollBottom: () => void,
  showLatest: () => void,
) {
  const nearBottom = childNearBottom(childScroller());
  update();
  if (!isCurrentLog()) return;
  if (nearBottom)
    requestAnimationFrame(() => {
      if (isCurrentLog()) scrollBottom();
    });
  else showLatest();
}

export const subagentKey = (item: SubagentItem) => item.child_id || item.call_id || "";

const modelText = (item: SubagentItem) => [item.tier, item.actual_model ?? item.model].filter(Boolean).join(" · ");
const triggerTag = (item: SubagentItem) => (item.automatic ? (item.trigger === "prefetch" ? "预取" : "防滑坡") : "");

function StateBadge(props: { state: string; spin?: boolean }) {
  return (
    <span class={`subagent-badge state-${props.state}`}>
      <Show when={props.spin ?? props.state === "running"}>
        <span class="spinner sm" aria-hidden="true" />
      </Show>
      <span>{subagentStateLabel(props.state)}</span>
    </span>
  );
}

/**
 * “结果待送达”一行：子代理已完成，结果要等主会话结束当前回合才送进去。onDeliver 是将来的送达接口；
 * 没有时按钮只解释何时送达 / Pending-delivery strip; without a delivery RPC the button explains when it will arrive.
 */
export function DeliverNote(props: { onDeliver?: () => Promise<unknown> | void }) {
  const [hint, setHint] = createSignal("");
  const deliver = async () => {
    if (!props.onDeliver) {
      setHint(DELIVER_AFTER_TURN_HINT);
      return;
    }
    setHint("正在送达…");
    try {
      await props.onDeliver();
      setHint("已请求送达");
    } catch (e) {
      setHint("送达失败：" + (e instanceof Error ? e.message : String(e)));
    }
  };
  return (
    <div class="subagent-deliver">
      <span>已完成，结果还没送进主会话</span>
      <Show
        when={props.onDeliver}
        fallback={
          <span class="subagent-deliver-hint" title={DELIVER_AFTER_TURN_HINT}>
            · 结束当前回合后送达
          </span>
        }
      >
        <button type="button" class="btn-link" title="把结果送进主会话" onClick={() => void deliver()}>
          现在送达
        </button>
      </Show>
      <Show when={hint()}>
        <span role="status">{hint()}</span>
      </Show>
    </div>
  );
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
  running: "进行中",
  ready_to_verify: "待验收",
  needs_work: "需修改",
  accepted: "已验收",
} as const;

const residentPhaseLabel = {
  running: "运行中",
  standby: "待命",
  quota_paused: "额度暂停",
  released: "已释放",
} as const;

const tierLabels: Record<string, string> = { low: "低档", med: "中档", high: "高档", xhigh: "超高档" };
const tokenNumber = new Intl.NumberFormat("zh-CN");
const countTokens = (value: number | null) => (value === null ? "未报告" : tokenNumber.format(value));
const usageTokens = (row: TeamUsageTokens) =>
  `未缓存输入 ${countTokens(row.input)} · 缓存读 ${countTokens(row.cache_read)} · 缓存写 ${countTokens(row.cache_write)} · 输出 ${countTokens(row.output)}`;
const costText = (usd: number | null) =>
  usd === null ? "" : ` · 已报告费用 $${usd.toLocaleString("en-US", { maximumFractionDigits: 6 })}`;

function TeamUsage(props: { usage: NonNullable<TeamBoard["usage"]> }) {
  const tierOrder = Object.keys(tierLabels);
  const tierRank = (k: string) => {
    const idx = tierOrder.indexOf(k);
    return idx === -1 ? Number.MAX_SAFE_INTEGER : idx;
  };
  const buckets = () => Object.keys(props.usage.tiers).sort((a, b) => tierRank(a) - tierRank(b));
  const Bucket = (p: { title: string; bucket: TeamUsageBucket }) => (
    <details class="team-usage-bucket">
      <summary>
        <b>{p.title}</b> · {p.bucket.attempts.length} 次
        <span>
          {usageTokens(p.bucket)}
          {costText(p.bucket.cost_usd)}
        </span>
      </summary>
      <ul>
        <For each={p.bucket.attempts}>
          {(row) => (
            <li>
              <b>{row.label || row.child}</b> · {[row.provider, row.model].filter(Boolean).join("/") || "路由未报告"}
              <Show when={row.partial}> · 计费未结清</Show>
              <span>
                {usageTokens(row)}
                {costText(row.cost_usd)}
              </span>
            </li>
          )}
        </For>
      </ul>
    </details>
  );
  return (
    <div class="team-usage" aria-label="团队用量">
      <h4>团队用量</h4>
      <p class="muted">小计只加已报告的数据，进行中的尝试按当前用量计。</p>
      <For each={buckets()} fallback={<p class="muted">暂无成员计费记录。</p>}>
        {(tier) => <Bucket title={tierLabels[tier] ?? tier} bucket={props.usage.tiers[tier]} />}
      </For>
      <Show when={props.usage.keeper.attempts.length} fallback={<p class="muted">缓存保活 keeper：0 次</p>}>
        <Bucket title="缓存保活 keeper" bucket={props.usage.keeper} />
      </Show>
    </div>
  );
}

export function TeamCards(props: { board?: TeamBoard; sessionId: string }) {
  const cards = createMemo(() => props.board?.cards ?? []);
  const names = createMemo(() => new Map(cards().map((card) => [card.child, card.label])));
  const name = (id: string) => (id === props.sessionId ? "主会话" : names().get(id) || id);
  return (
    <Show when={cards().length}>
      <section class="team-board" aria-label="Ultra 团队看板">
        <h3 class="panel-section-title">
          团队看板 <small>· {cards().length} 张卡</small>
        </h3>
        <ul>
          <For each={cards()}>
            {(card) => (
              <li class="team-card">
                <h4>{card.task}</h4>
                <p class="team-assignment">
                  {card.owner === props.sessionId ? "主会话" : "组长 " + name(card.owner)} → 执行 {name(card.child)}
                </p>
                <p class="team-states">
                  <span class="team-tag" classList={{ "job-running": card.job_state === "running" }}>
                    作业：{card.job_state === "succeeded" ? "完成" : subagentStateLabel(card.job_state)}
                  </span>
                  <span class="team-tag">
                    驻留：{card.resident_phase ? residentPhaseLabel[card.resident_phase] : "未驻留"}
                  </span>
                  <strong class={"team-tag card-" + card.card_state}>
                    <Show when={card.card_state === "accepted"}>
                      <Icon name="check" size={12} />
                    </Show>
                    {cardStateLabel[card.card_state]}
                  </strong>
                </p>
                <dl>
                  <dt>验收条件</dt>
                  <dd>
                    {card.acceptance.kind === "named_test" ? (
                      <>
                        <code>{card.acceptance.command}</code>
                        <br />
                        <span class="muted">
                          目录：<code>{card.acceptance.cwd}</code>
                        </span>
                      </>
                    ) : (
                      card.acceptance.criterion || "由负责人审阅交付物"
                    )}
                  </dd>
                  <dt>产物</dt>
                  <dd>
                    <For each={card.artifacts} fallback={<span class="muted">暂无</span>}>
                      {(ref) => <code class="team-artifact">{ref}</code>}
                    </For>
                  </dd>
                  <dt>待决问题</dt>
                  <dd>
                    <Show when={card.open_questions.length} fallback={<span class="muted">无</span>}>
                      <ul>
                        <For each={card.open_questions}>
                          {(q) => (
                            <li>
                              {q.text}{" "}
                              <span class="muted">
                                （{name(q.asker)} 提问，{name(q.owner)} 决定）
                              </span>
                            </li>
                          )}
                        </For>
                      </ul>
                    </Show>
                  </dd>
                </dl>
              </li>
            )}
          </For>
        </ul>
        <Show when={props.board?.usage}>{(usage) => <TeamUsage usage={usage()} />}</Show>
      </section>
    </Show>
  );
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
          <p class="inline-note" role="alert">
            列表加载失败：{error()}
            {props.hasItems ? "。下面只显示本地已知的子代理。" : ""}{" "}
            <button
              type="button"
              class="btn-secondary btn-sm"
              disabled={props.loading || !props.onRetry}
              onClick={() => props.onRetry?.()}
            >
              重试
            </button>
          </p>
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
      memory.childId = undefined;
      memory.reveal = false;
      if (!document.activeElement?.matches(".panel-tab")) row.focus({ preventScroll: true });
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

function ChildTaskText(props: { text: string; earlier?: boolean }) {
  const [expanded, setExpanded] = createSignal(false);
  const [clipped, setClipped] = createSignal(false);
  let text!: HTMLDivElement;
  // 切到账本页签时整块隐藏，高度为 0；那时重测会把“展开全文”拿掉，切回来又冒出来把最新处顶走。
  // While the tab is hidden the box measures 0; remeasuring then would drop the expand button and shove the bottom on return.
  const measure = () => {
    if (!expanded() && text.clientHeight > 0) setClipped(text.scrollHeight > text.clientHeight + 1);
  };
  onMount(() => {
    const observer = new ResizeObserver(measure);
    observer.observe(text);
    onCleanup(() => observer.disconnect());
  });
  createEffect(() => {
    props.text;
    expanded();
    queueMicrotask(measure);
  });
  return (
    <>
      <div
        ref={text}
        class={props.earlier ? "cs-task-text child-session-pre" : "cs-task-text"}
        classList={{ clamp: !expanded() }}
      >
        {props.text}
      </div>
      <Show when={expanded() || clipped()}>
        <button type="button" class="cs-expand" aria-expanded={expanded()} onClick={() => setExpanded(!expanded())}>
          {expanded() ? "收起" : "展开全文"}
        </button>
      </Show>
    </>
  );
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
  return (
    <details
      class="fold act cs-process"
      classList={{ "is-running": counts().running > 0, "is-failed": counts().failed > 0 }}
      open={isOpen()}
    >
      <summary
        onClick={(event) => {
          event.preventDefault();
          setOpened(!isOpen());
        }}
      >
        <span
          class={"act-dot is-" + (counts().running ? "running" : counts().failed ? "failed" : "done")}
          aria-hidden="true"
        />
        <span class="k">过程</span>
        <span class="s">
          {counts().count} 次工具{counts().running ? " · 进行中 " + counts().running : ""}
        </span>
        <Show when={counts().failed}>
          <span class="t group-fail-badge">{counts().failed} 失败</span>
        </Show>
        <span class="chev" aria-hidden="true" />
      </summary>
      <ToolActivity events={props.round.toolEvents} />
      <Show when={props.round.reasoningText || props.round.reasoningDeferred}>
        <Thinking
          reasoning={props.round.reasoningText}
          deferred={props.round.reasoningDeferred}
          live={props.running}
          foldId={props.foldId}
        />
      </Show>
    </details>
  );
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
      setReads((prev) => ({ ...prev, [messageId]: e instanceof Error ? e.message : String(e) }));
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
          <div
            class="cs-tabs"
            role="tablist"
            aria-label="子代理会话详情"
            onKeyDown={(event) => {
              if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
              event.preventDefault();
              focusTab(
                event.key === "Home" ? "log" : event.key === "End" ? "ledger" : tab() === "log" ? "ledger" : "log",
              );
            }}
          >
            <button
              type="button"
              role="tab"
              id={id + "-log"}
              aria-selected={tab() === "log"}
              aria-controls={id + "-log-panel"}
              tabIndex={tab() === "log" ? 0 : -1}
              onClick={() => props.onTab("log")}
            >
              记录
            </button>
            <button
              type="button"
              role="tab"
              id={id + "-ledger"}
              aria-selected={tab() === "ledger"}
              aria-controls={id + "-ledger-panel"}
              tabIndex={tab() === "ledger" ? 0 : -1}
              onClick={() => props.onTab("ledger")}
            >
              账本 {taskCount()}
            </button>
          </div>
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
                      const dot = () => {
                        const s = round().terminalStatus;
                        return s === "succeeded" ? "done" : s === undefined || s === "failed" ? "failed" : "stopped";
                      };
                      return (
                        <details class="fold act cs-earlier">
                          <summary>
                            <span class={"act-dot is-" + dot()} aria-hidden="true" />
                            <span class="k">第 {index() + 1} 轮</span>
                            <span class="s">
                              {subagentStateLabel(
                                round().terminalStatus === "succeeded"
                                  ? "completed"
                                  : (round().terminalStatus ?? "failed"),
                              )}{" "}
                              · {childProcessCounts(round()).count} 次工具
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
