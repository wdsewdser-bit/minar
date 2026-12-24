import { createMemo, For, onCleanup, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { isFoldOpen } from "../../lib/foldState.ts";
import { formatDuration } from "../../lib/format/time.ts";
import { toolDisplayName } from "../../lib/toolNames.ts";
import { createQuiet } from "../../state/store.ts";
import type { DurableEvent } from "../../types.ts";
import { Thinking } from "./Thinking.tsx";
import { cleanRationale, firstLine, isInteractiveTool, ToolCard, toolActivity } from "./ToolActivity.tsx";
import { groupTimeline } from "./toolTimeline.ts";
import type { GroupChildSegment } from "./turnFlow.ts";

/**
 * 会话已无运行回合，或工具所在的回合已结束时，仍停在进行中的工具是被中断的；已转入后台、作业还在跑的除外。
 * With no active run, or once the tool's own run is over, a still-running tool was interrupted,
 * unless it was handed to the background and its job is still running.
 */
export const settledTool = (tool: Record<string, unknown>, idle: boolean, inBackground = false) => {
  if ((tool.state ?? "running") !== "running") return tool;
  if (inBackground) return tool.background === true ? tool : { ...tool, background: true };
  return idle && tool.background !== true ? { ...tool, state: "interrupted" } : tool;
};

/** 正文之间单独的一步 / A single step between two texts. */
export function ToolStep(props: {
  events: DurableEvent[] | undefined;
  settled: boolean;
  inBackground: boolean;
  now: number;
}) {
  const events = createQuiet(() => props.events),
    settled = createQuiet(() => props.settled),
    inBackground = createQuiet(() => props.inBackground);
  const latest = createMemo(() => toolActivity(events() ?? [])[0]);
  const tool = createMemo(() => latest() && settledTool(latest(), settled(), inBackground()));
  return (
    <Show when={tool()}>
      {(t) => (
        <div class="flow-tool">
          <ToolCard tool={t()} now={props.now} />
        </div>
      )}
    </Show>
  );
}

/** Offsets of the step lists that were scrolled up, kept across remounts. All others follow their end. */
const flowGroupScroll = new Map<string, number>();

export function ToolGroup(props: {
  foldId: string;
  items: GroupChildSegment[];
  callData: Map<string, DurableEvent[]>;
  idle: boolean;
  runEnded?: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  now: number;
  running: boolean;
  isLast: boolean;
  thinkingScroll: Map<string, number>;
  layoutOrder: readonly string[];
  reasoningFoldId: (item: Extract<GroupChildSegment, { kind: "reasoning" }>) => string;
}) {
  const foldId = () => props.foldId;
  const open = createMemo(() => isFoldOpen(foldId()));
  // 展开后的步骤在固定高度的内部区域里滚动：停在底部时跟随新步骤，往上翻时保持位置
  // Open steps scroll inside a bounded viewport: follow new steps when pinned to the bottom, hold still otherwise.
  const bindBody = (el: HTMLDivElement) => {
    const atBottom = () => el.scrollHeight - el.scrollTop - el.clientHeight <= 4;
    const restore = () => {
      el.scrollTop = flowGroupScroll.get(foldId()) ?? el.scrollHeight;
    };
    let restoring = true;
    const onScroll = () => {
      if (restoring) return;
      if (atBottom()) flowGroupScroll.delete(foldId());
      else flowGroupScroll.set(foldId(), el.scrollTop);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    const follow = () => {
      if (!flowGroupScroll.has(foldId())) el.scrollTop = el.scrollHeight;
    };
    const mo = new MutationObserver(follow);
    mo.observe(el, { childList: true, subtree: true, characterData: true });
    const ro = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(follow);
    ro?.observe(el);
    queueMicrotask(() => {
      restore();
      requestAnimationFrame(() => {
        restore();
        restoring = false;
      });
    });
    onCleanup(() => {
      el.removeEventListener("scroll", onScroll);
      mo.disconnect();
      ro?.disconnect();
    });
  };
  const settled = (callId: string) => props.idle || !!props.runEnded?.(callId);
  const toolFor = (callId: string) => {
    const t = toolActivity(props.callData.get(callId) ?? [])[0];
    return t ? settledTool(t, settled(callId), !!props.inBackground?.(callId)) : undefined;
  };
  const step = (callId: string) => (
    <ToolStep
      events={props.callData.get(callId)}
      settled={settled(callId)}
      inBackground={!!props.inBackground?.(callId)}
      now={props.now}
    />
  );
  const tools = createMemo(() =>
    props.items
      .filter((item): item is Extract<GroupChildSegment, { kind: "tool" }> => item.kind === "tool")
      .map(
        (item) =>
          toolFor(item.callId) ?? { call_id: item.callId, state: settled(item.callId) ? "interrupted" : "running" },
      ),
  );
  const stepCount = () => tools().length;
  const isRunning = () => tools().some((t) => (t.state ?? "running") === "running");
  const failedCount = () => tools().filter((t) => t.state === "failed").length;
  const runningAgents = () =>
    tools().filter((t) => t.name === "subagent" && (t.state ?? "running") === "running").length;
  const interactiveTools = () => tools().filter(isInteractiveTool);
  const activeTool = () => [...tools()].reverse().find((t) => (t.state ?? "running") === "running") ?? tools().at(-1);
  const timeline = createMemo(() => groupTimeline(tools(), props.now));
  const actionSummary = () => {
    const t = activeTool();
    if (!t) return "工具调用";
    return (
      cleanRationale(t.rationale) ||
      firstLine(t.command_summary) ||
      (t.name ? toolDisplayName(String(t.name)) : "工具调用")
    );
  };
  return (
    <div class="fold-wrap flow-group-wrap">
      <Fold
        class={`fold act flow-group${isRunning() ? " is-running" : ""}${failedCount() > 0 ? " is-failed" : ""}`}
        id={foldId()}
        summary={
          <>
            <span
              class={`act-dot is-${isRunning() ? "running" : failedCount() > 0 ? "failed" : "done"}`}
              aria-hidden="true"
            />
            <span class="chev" aria-hidden="true" />
            <span class="k">{`${stepCount()} 步`}</span>
            <span class="s">{actionSummary()}</span>
            <Show when={runningAgents() > 0}>
              <span class="t group-agents">{`${runningAgents()} 个子代理运行中`}</span>
            </Show>
            <Show when={failedCount() > 0}>
              <span class="t group-fail-badge">{`${failedCount()} 项失败`}</span>
            </Show>
            {/* 每步一个点：折叠时也能看到进度、失败和合计耗时 / One mark per step plus the total time, visible while collapsed. */}
            <span class="tl-strip" aria-hidden="true">
              <Show when={timeline().more > 0}>
                <span class="tl-more">+{timeline().more}</span>
              </Show>
              <For each={timeline().marks}>{(mark) => <i class={"tl-mark is-" + mark} />}</For>
            </span>
            <Show when={timeline().totalMs > 0}>
              <span class="t tl-total">{formatDuration(Math.round(timeline().totalMs))}</span>
            </Show>
          </>
        }
      >
        <div class="flow-group-body" ref={bindBody}>
          <For each={props.items}>
            {(item, idx) => (
              <Show
                when={item.kind === "tool"}
                fallback={
                  <Thinking
                    reasoning={(item as Extract<GroupChildSegment, { kind: "reasoning" }>).text}
                    live={props.running && props.isLast && idx() === props.items.length - 1}
                    foldId={props.reasoningFoldId(item as Extract<GroupChildSegment, { kind: "reasoning" }>)}
                    scrollPositions={props.thinkingScroll}
                    layoutOrder={props.layoutOrder}
                  />
                }
              >
                {step((item as Extract<GroupChildSegment, { kind: "tool" }>).callId)}
              </Show>
            )}
          </For>
        </div>
      </Fold>
      <Show when={!open() && interactiveTools().length > 0}>
        <div class="flow-group-alerts">
          <KeyedFor each={interactiveTools()} by={(t) => String(t.call_id)}>
            {(t) => (
              <div class="flow-tool">
                <ToolCard tool={t()} now={props.now} />
              </div>
            )}
          </KeyedFor>
        </div>
      </Show>
    </div>
  );
}
