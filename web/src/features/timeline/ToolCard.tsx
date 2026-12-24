import { createEffect, createMemo, createSignal, Show, useContext } from "solid-js";
import { AgentAvatar } from "../../components/AgentAvatar.tsx";
import { Fold } from "../../components/Fold.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { isFoldOpen } from "../../lib/foldState.ts";
import { formatDuration, formatElapsed } from "../../lib/format/time.ts";
import { toolDisplayName, toolVerb } from "../../lib/toolNames.ts";
import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";
import { chatImagePreviewOn } from "../attachments/gallery.ts";
import { PrefetchBody } from "./PrefetchBody.tsx";
import { prefetchSummary } from "./prefetch.ts";
import type { ToolData } from "./toolCalls.ts";
import { ChildSessionOpener, SubagentLive, ToolContentReader } from "./toolContext.ts";
import { formatToolDisplay, formatToolOutput } from "./toolOutput.ts";
import {
  cleanRationale,
  firstLine,
  isInteractiveTool,
  plainLine,
  RATIONALE_PREFIX,
  runCodeHint,
  subagentSummary,
  toolStateLabel,
  usageLabel,
} from "./toolText.ts";
import { timelineMark } from "./toolTimeline.ts";

export function ToolCard(props: {
  tool: ToolData;
  now: number;
  onSkipPrefetch?: (callId: string) => Promise<unknown>;
}) {
  const [skipError, setSkipError] = createSignal("");
  const openChild = useContext(ChildSessionOpener);
  const childId = () =>
    props.tool.child_session === true && typeof props.tool.child_id === "string" ? props.tool.child_id : undefined;
  // 折叠时不渲染正文 / Render the body only once opened.
  const tool = () => props.tool;
  const readContent = useContext(ToolContentReader);
  // Every event of the turn brings an equal copy; only another output is worth a read.
  const contentRef = createMemo(
    () => tool().replayContent as { sessionId: string; seq: string } | undefined,
    undefined,
    {
      equals: (a, b) => a?.sessionId === b?.sessionId && a?.seq === b?.seq,
    },
  );
  const [contentError, setContentError] = createSignal<string>();
  const [contentLoading, setContentLoading] = createSignal<string>();
  const loadContent = async (ref: { sessionId: string; seq: string }) => {
    if (!readContent) return;
    setContentError(undefined);
    setContentLoading(ref.seq);
    try {
      await readContent(ref.sessionId, ref.seq);
    } catch {
      if (contentRef()?.seq === ref.seq) setContentError(ref.seq);
    } finally {
      setContentLoading((active) => (active === ref.seq ? undefined : active));
    }
  };
  const chatName = () => [label(), firstLine(tool().command_summary)].filter(Boolean).join(" · ");
  if (tool().name === "tier") {
    const t = tool();
    const advice = t.advice as ToolData | undefined;
    const suffix = String(t.reason).startsWith("api_unavailable")
      ? "API 不可用，回退基准"
      : t.reason === "downgrade_wait_cache_preserved"
        ? "等待连续降档确认，保留缓存"
        : t.reason === "upgrade_only"
          ? "只升不降，保留缓存"
          : t.adopted
            ? String(advice?.reason ?? t.reason)
            : "保守策略，保留现档";
    return (
      <p class="fold-line auto-tier">{`自动 · ${advice?.mode === "effort" ? `思考 ${String(t.selected_effort)}` : String(t.selected)}（${suffix}）`}</p>
    );
  }
  const isSubagent = () => tool().name === "subagent";
  const isPrefetch = () => tool().name === "prefetch";
  const final = () => tool().final as ToolData | undefined;
  const isFailed = () => tool().state === "failed" && !final();
  const isRunning = () => !final() && String(tool().state ?? "running") === "running";
  const conclusion = () =>
    isFailed() ? (tool().error ?? tool().output) : (tool().output ?? tool().summary ?? tool().error);
  const usageText = () => (isSubagent() ? usageLabel(tool().usage) : null);
  const foldId = createMemo(() => `tool:${String(tool().call_id ?? "")}`);
  const open = createMemo(() => isFoldOpen(foldId()));
  createEffect(() => {
    const ref = contentRef();
    if (ref && open()) void loadContent(ref);
  });
  const elapsed = () =>
    isRunning() && (isPrefetch() || typeof tool().started_at_ms === "number")
      ? Math.max(Number(tool().duration_ms ?? 0), props.now - Number(tool().started_at_ms ?? props.now))
      : Number(tool().duration_ms ?? 0);
  // 子代理行：名字、最新进展、耗时。状态、汇报和起止时间只取同一次派发的列表项，续用的旧派发不借新结果 /
  // Subagent rows show name, latest progress and duration. Timing and reports only come from the list entry of this dispatch.
  const live = useContext(SubagentLive);
  const str = (value: unknown) => (typeof value === "string" && value.trim() ? value : undefined);
  const child = () => (isSubagent() ? live?.lookup(str(tool().child_id), str(tool().call_id)) : undefined);
  const dispatch = () => {
    const item = child();
    return item && item.call_id === tool().call_id ? item : undefined;
  };
  const agentName = () => str(tool().subagent_name) ?? str(child()?.name) ?? "";
  const agentLine = () => plainLine(agentLineRaw());
  const agentLineRaw = () => {
    const task = str(tool().task_summary) ?? str(child()?.task_summary);
    if (isFailed()) return firstLine(str(tool().error) ?? str(dispatch()?.error) ?? str(tool().output) ?? task);
    if (isRunning()) return firstLine(str(dispatch()?.latest_report?.text) ?? task);
    return firstLine(str(tool().summary) ?? str(dispatch()?.latest_report?.text) ?? task);
  };
  const agentTime = () => {
    if (isRunning()) {
      const start =
        dispatch()?.started_at_ms ??
        (typeof tool().started_at_ms === "number" ? Number(tool().started_at_ms) : undefined);
      return start === undefined ? "" : "已 " + formatElapsed((Math.max(live?.now() ?? 0, props.now) - start) / 1000);
    }
    const ms = typeof tool().duration_ms === "number" ? Number(tool().duration_ms) : dispatch()?.duration_ms;
    return typeof ms === "number" ? formatDuration(ms) : "";
  };
  const label = () =>
    isPrefetch() ? "预取" : isSubagent() ? "子代理" : toolDisplayName(String(tool().name ?? "工具"));
  // 行首只写动作，工具原名进悬停提示；没有任何说明时拿原名当对象 / The row leads with a verb; the raw tool name moves to the tooltip and stands in when there is nothing else to show.
  const verb = () => (isPrefetch() ? "预取" : isSubagent() ? "派发" : toolVerb(String(tool().name ?? "")));
  const detail = () => {
    if (isPrefetch()) return { state: "", label: "", rest: prefetchSummary(tool()) };
    const state = String(tool().state ?? "running");
    if (isSubagent()) return { state, label: toolStateLabel(state), rest: subagentSummary(tool()) };
    const hint = runCodeHint(tool());
    return {
      state,
      label: tool().background === true && isRunning() ? "后台运行中" : (hint ? "脚本" : "") + toolStateLabel(state),
      rest:
        [hint, isRunning() ? firstLine(tool().command_summary) : null, cleanRationale(tool().rationale)]
          .filter(Boolean)
          .join(" · ") || label(),
    };
  };
  const summaryDetail = createMemo(detail);
  const stateChip = () => (
    <Show when={summaryDetail().state}>
      <span class={"st st-" + summaryDetail().state} classList={{ "has-rest": !!summaryDetail().rest }}>
        {summaryDetail().label}
      </span>
    </Show>
  );
  const fullRationale = () =>
    String(tool().rationale ?? "")
      .trim()
      .replace(RATIONALE_PREFIX, "");
  const showTime = () =>
    typeof tool().duration_ms === "number" ||
    (isRunning() && (isPrefetch() || typeof tool().started_at_ms === "number"));
  const elapsedLabel = () =>
    elapsed() >= 60_000 && isRunning() ? `已 ${Math.floor(elapsed() / 60_000)} 分钟` : formatDuration(elapsed());
  const pass = () => isPrefetch() && final()?.action === "pass";
  // 进行中且还没有任何结果时，展开体显示骨架占位 / A running tool with no result yet shows a skeleton.
  const awaiting = () =>
    isRunning() && tool().display == null && tool().output == null && tool().error == null && !contentRef();
  /** The dot of the row; "attn" waits for the user. */
  const dotState = () => {
    const mark = timelineMark(tool());
    const over = mark === "done" || mark === "stopped";
    return over && !final() && isInteractiveTool(tool()) ? "attn" : mark;
  };
  const hasOpenBtn = () => isSubagent() && !!openChild && !!childId();
  const hasSkipBtn = () => isPrefetch() && !final() && tool().skippable === true && !!props.onSkipPrefetch;
  const hasName = () => Boolean(agentName() && isSubagent());
  const hasLatest = () => Boolean(isSubagent() && agentLine());
  return (
    <div
      class={`${isSubagent() ? "fold-wrap subagent-wrap" : "fold-wrap"}${hasOpenBtn() ? " has-sa-open" : ""}${hasSkipBtn() ? " has-fold-action" : ""}`}
    >
      <Fold
        class={`fold act tool-card${isPrefetch() ? " prefetch-card" : ""}${pass() ? " prefetch-pass" : ""}${isSubagent() ? " subagent-card" : ""}${hasName() ? " has-sa-name" : ""}${hasLatest() ? " has-sa-latest" : ""}${isFailed() ? " is-failed" : ""}${isRunning() ? " is-running" : ""}`}
        id={foldId()}
        summary={
          <>
            <span class={"act-dot is-" + dotState()} aria-hidden="true" />
            <span class="chev" aria-hidden="true" />
            <span class="k" title={label()}>
              {verb()}
            </span>{" "}
            <span class="tool-summary-copy">
              <Show when={!isSubagent()}>{stateChip()}</Show>
              <span class="s">{summaryDetail().rest}</span>
              <Show when={isSubagent()}>{stateChip()}</Show>
            </span>
            <Show when={agentName() && isSubagent()}>
              <AgentAvatar name={agentName()} size={16} />
              <span class="sa-name" title={agentName()}>
                {agentName()}
              </span>
            </Show>
            <Show when={isSubagent() && agentLine()}>
              <span class="sa-latest">{agentLine()}</span>
            </Show>
            <Show when={isSubagent() ? agentTime() : showTime()}>
              <span class="t">{isSubagent() ? agentTime() : elapsedLabel()}</span>
            </Show>
            <Show when={chatImagePreviewOn()}>
              <ChatImageThumbs name={chatName} images={tool().images} />
            </Show>
          </>
        }
      >
        <Show
          when={isPrefetch()}
          fallback={
            <div class="fold-body">
              <Show when={!isSubagent() && fullRationale() && fullRationale() !== cleanRationale(tool().rationale)}>
                <p>{fullRationale()}</p>
              </Show>
              <Show when={openChild && childId()}>
                {(id) => (
                  <button type="button" class="btn-secondary" onClick={() => openChild?.(id())}>
                    查看子会话
                  </button>
                )}
              </Show>
              <Show when={isSubagent() && (tool().trigger_reason || tool().brief)}>
                <div class="subagent-section subagent-trigger">
                  <strong>触发原因</strong>
                  <Show when={tool().trigger_reason}>
                    <p>{String(tool().trigger_reason)}</p>
                  </Show>
                  <Show when={tool().brief}>
                    <details class="nested">
                      <summary>任务输入</summary>
                      <pre>{String(tool().brief)}</pre>
                    </details>
                  </Show>
                </div>
              </Show>
              <Show when={isSubagent() && (typeof tool().duration_ms === "number" || usageText())}>
                <p class="subagent-meta">
                  <Show when={typeof tool().duration_ms === "number"}>
                    <span>{`耗时 ${String(tool().duration_ms)} ms`}</span>
                  </Show>
                  <Show when={usageText()}>
                    <span>{typeof tool().duration_ms === "number" ? ` · ${usageText()}` : usageText()}</span>
                  </Show>
                </p>
              </Show>
              <Show when={contentRef()}>
                {(ref) => (
                  <p class="muted" role="status">
                    {contentLoading() === ref().seq ? "正在加载完整工具输出…" : "完整工具输出尚未加载"}
                    <Show when={contentError() === ref().seq}>
                      <button type="button" class="btn-secondary" onClick={() => void loadContent(ref())}>
                        重试
                      </button>
                    </Show>
                  </p>
                )}
              </Show>
              <Show when={awaiting() && !isSubagent()}>
                <div class="act-skeleton" role="status" aria-label="等待工具结果">
                  <i />
                  <i />
                  <i />
                </div>
              </Show>
              <Show
                when={isSubagent()}
                fallback={
                  <Show when={!awaiting()}>
                    <pre
                      data-tool-kind={
                        typeof (tool().display as ToolData | undefined)?.kind === "string"
                          ? String((tool().display as ToolData).kind)
                          : undefined
                      }
                    >
                      {formatToolDisplay(tool().display, label()) ??
                        (tool().output != null
                          ? formatToolOutput(tool().output, label())
                          : String(tool().error ?? "等待工具结果"))}
                    </pre>
                  </Show>
                }
              >
                <div class="subagent-section subagent-conclusion">
                  <strong>{isFailed() ? "失败原因" : "子代理结论"}</strong>
                  {/* 结论是散文，按 Markdown 渲染；失败原因保留等宽原文 / Conclusions are prose; failure reasons stay verbatim. */}
                  <Show
                    when={!isFailed() && conclusion() != null}
                    fallback={<pre>{String(conclusion() ?? "等待子代理结论")}</pre>}
                  >
                    <div class="subagent-prose">
                      <Markdown text={String(conclusion())} />
                    </div>
                  </Show>
                </div>
              </Show>
              <Show when={!chatImagePreviewOn()}>
                <ChatImageThumbs name={chatName} images={tool().images} grid />
              </Show>
              <Show when={tool().output_truncated}>
                <p class="muted">显示摘要，完整输出保存在工具记录中</p>
              </Show>
            </div>
          }
        >
          <PrefetchBody tool={tool()} />
        </Show>
      </Fold>
      <Show when={isSubagent() && openChild && childId()}>
        {(id) => (
          <button
            type="button"
            class="sa-open"
            aria-label={"查看子代理 " + (agentName() || id())}
            onClick={() => openChild?.(id())}
          >
            查看
          </button>
        )}
      </Show>
      <Show when={isPrefetch() && !final() && tool().skippable === true && props.onSkipPrefetch}>
        <button
          type="button"
          class="btn-secondary btn-sm fold-action"
          onClick={() =>
            void props.onSkipPrefetch!(String(tool().call_id)).catch(() => setSkipError("跳过失败，请重试"))
          }
        >
          跳过调查，继续本轮
        </button>
        <Show when={skipError()}>
          <p role="alert" class="warn-text">
            {skipError()}
          </p>
        </Show>
      </Show>
    </div>
  );
}
