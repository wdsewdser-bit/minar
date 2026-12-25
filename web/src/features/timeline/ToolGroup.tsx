import { createMemo, For, onCleanup, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { count, t } from "../../i18n/translate.ts";
import { isFoldOpen } from "../../lib/foldState.ts";
import { formatDuration } from "../../lib/format/time.ts";
import { toolDisplayName } from "../../lib/toolNames.ts";
import { createQuiet } from "../../state/store.ts";
import type { DurableEvent } from "../../types.ts";
import { Thinking } from "./Thinking.tsx";
import { ToolCard } from "./ToolCard.tsx";
import { childAction, isToolRunning, type ToolData, toolActivity } from "./toolCalls.ts";
import { cleanRationale, firstLine, isInteractiveTool } from "./toolText.ts";
import { groupTimeline } from "./toolTimeline.ts";
import type { GroupChildSegment } from "./turnFlow.ts";

/** Once its run is over, a tool that still says it runs was interrupted, unless it was handed to the background and
 *  its job goes on. */
export const settledTool = (tool: ToolData, settled: boolean, inBackground = false) => {
  if (!isToolRunning(tool)) return tool;
  if (inBackground) return tool.background === true ? tool : { ...tool, background: true };
  return settled && tool.background !== true ? { ...tool, state: "interrupted" } : tool;
};

/** A single step between two texts. */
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

/** Open steps scroll inside a box of limited height. It follows new steps while it is at its end and holds still
 *  otherwise. */
function followSteps(el: HTMLDivElement, foldId: () => string) {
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
}

/** The group in one line. One mark per step and the total time show the progress while the group is closed. */
function GroupSummary(props: { tools: ToolData[]; running: ToolData[]; failed: number; now: number }) {
  const agents = () => props.running.filter((t) => t.name === "subagent" && !childAction(t)).length;
  const timeline = createMemo(() => groupTimeline(props.tools, props.now));
  const action = () => {
    const tool = props.running.at(-1) ?? props.tools.at(-1);
    return (
      cleanRationale(tool?.rationale) ||
      firstLine(tool?.command_summary) ||
      (tool?.name ? toolDisplayName(String(tool.name)) : t("Tool calls"))
    );
  };
  return (
    <>
      <span
        class={`act-dot is-${props.running.length ? "running" : props.failed ? "failed" : "done"}`}
        aria-hidden="true"
      />
      <span class="chev" aria-hidden="true" />
      <span class="k">{count(props.tools.length, "{n} action", "{n} actions")}</span>
      <span class="s">{action()}</span>
      <Show when={agents() > 0}>
        <span class="t group-agents">{count(agents(), "{n} subagent running", "{n} subagents running")}</span>
      </Show>
      <Show when={props.failed > 0}>
        <span class="t group-fail-badge">{t("{n} failed", { n: props.failed })}</span>
      </Show>
      <span class="tl-strip" aria-hidden="true">
        <Show when={timeline().more > 0}>
          <span class="tl-more">+{timeline().more}</span>
        </Show>
        <For each={timeline().marks}>{(mark) => <i class={`tl-mark is-${mark}`} />}</For>
      </span>
      <Show when={timeline().totalMs > 0}>
        <span class="t tl-total">{formatDuration(Math.round(timeline().totalMs))}</span>
      </Show>
    </>
  );
}

/** Steps without text between them. A step that waits for the reader stays visible while the group is closed. */
export function ToolGroup(props: {
  foldId: string;
  items: GroupChildSegment[];
  callData: Map<string, DurableEvent[]>;
  settled: (callId: string) => boolean;
  inBackground: (callId: string) => boolean;
  now: number;
  /** The last step is still being written. */
  streaming: boolean;
  model: string | undefined;
  thinkingScroll: Map<string, number>;
  layoutOrder: readonly string[];
  reasoningFoldId: (item: Extract<GroupChildSegment, { kind: "reasoning" }>) => string;
}) {
  const open = createMemo(() => isFoldOpen(props.foldId));
  const tools = createMemo(() =>
    props.items.flatMap((item): ToolData[] => {
      if (item.kind !== "tool") return [];
      const tool = toolActivity(props.callData.get(item.callId) ?? [])[0] ?? { call_id: item.callId };
      return [settledTool(tool, props.settled(item.callId), props.inBackground(item.callId))];
    }),
  );
  const running = () => tools().filter(isToolRunning);
  const failed = () => tools().filter((t) => t.state === "failed").length;
  const waiting = () => tools().filter(isInteractiveTool);
  return (
    <div class="fold-wrap flow-group-wrap">
      <Fold
        class={`fold act flow-group${running().length ? " is-running" : ""}${failed() ? " is-failed" : ""}`}
        id={props.foldId}
        summary={<GroupSummary tools={tools()} running={running()} failed={failed()} now={props.now} />}
      >
        <div class="flow-group-body" ref={(el) => followSteps(el, () => props.foldId)}>
          <For each={props.items}>
            {(item, index) =>
              item.kind === "tool" ? (
                <ToolStep
                  events={props.callData.get(item.callId)}
                  settled={props.settled(item.callId)}
                  inBackground={props.inBackground(item.callId)}
                  now={props.now}
                />
              ) : (
                <Thinking
                  reasoning={item.text}
                  model={props.model}
                  status="unknown"
                  live={props.streaming && index() === props.items.length - 1}
                  foldId={props.reasoningFoldId(item)}
                  scrollPositions={props.thinkingScroll}
                  layoutOrder={props.layoutOrder}
                />
              )
            }
          </For>
        </div>
      </Fold>
      <Show when={!open() && waiting().length > 0}>
        <div class="flow-group-alerts">
          <KeyedFor each={waiting()} by={(t) => String(t.call_id)}>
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
