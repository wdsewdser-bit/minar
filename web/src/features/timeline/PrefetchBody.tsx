import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { PATH_LABELS, prefetchReasonLabel, prefetchStages, prefetchSummary } from "./prefetch.ts";
import type { ToolData } from "./toolCalls.ts";

export function PrefetchBody(props: { tool: ToolData }) {
  const final = () => props.tool.final as ToolData | undefined;
  const slices = () => (Array.isArray(final()?.slices) ? (final()!.slices as ToolData[]) : []);
  const stages = () => prefetchStages(props.tool);
  const cost = () => props.tool.cost as ToolData | undefined;
  const autoOff = () => props.tool.auto_off as ToolData | undefined;
  return (
    <div class="fold-body prefetch-body">
      <Show
        when={slices().length > 0}
        fallback={
          <p class="muted">
            {final() ? (final()!.action === "prefetch" ? "证据已注入，未列出代码段" : "没有注入代码") : "定位中…"}
          </p>
        }
      >
        <ul class="prefetch-slices">
          <For each={slices()}>
            {(sl) => (
              <li>
                <Icon name="file" size={13} />
                <span class="mono">{String(sl.path ?? "")}</span>
                <span class="muted mono">
                  {sl.start_line != null ? `第 ${sl.start_line}–${sl.end_line ?? sl.start_line} 行` : ""}
                </span>
                <Show when={sl.reason && /[\u4e00-\u9fff]/.test(String(sl.reason))}>
                  <span class="muted">{String(sl.reason)}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <dl class="facts">
        <For each={stages()}>
          {(stage) => (
            <>
              <dt>{stage.label}</dt>
              <dd>{stage.text}</dd>
            </>
          )}
        </For>
        <Show when={final()}>
          <dt>结论</dt>
          <dd>{prefetchSummary({ ...props.tool, decision_api_ms: undefined })}</dd>
        </Show>
        <Show when={final()?.reason_code === "precise_local" && prefetchReasonLabel(final())}>
          <dt>原因</dt>
          <dd>{prefetchReasonLabel(final())}</dd>
        </Show>
        <Show when={autoOff()}>
          <dt>自动降级</dt>
          <dd>{String(autoOff()!.reason ?? prefetchReasonLabel(autoOff()) ?? "净收益为负，已自动关闭决策 API")}</dd>
        </Show>
        <Show when={typeof props.tool.resolved_path === "string"}>
          <dt>路径</dt>
          <dd>{PATH_LABELS[String(props.tool.resolved_path)] ?? "其他"}</dd>
        </Show>
        <Show when={cost() && prefetchReasonLabel(cost())}>
          <dt>成本判断</dt>
          <dd>{prefetchReasonLabel(cost())}</dd>
        </Show>
        <Show when={typeof props.tool.decision_api_ms === "number" && Number(props.tool.decision_api_ms) > 0}>
          <dt>决策耗时</dt>
          <dd>{String(props.tool.decision_api_ms)} ms</dd>
        </Show>
      </dl>
    </div>
  );
}
