import type { ToolData } from "./toolCalls.ts";

const advice = (tool: ToolData) => tool.advice as ToolData | undefined;

function reason(tool: ToolData): string {
  if (String(tool.reason).startsWith("api_unavailable")) return "API 不可用，回退基准";
  if (tool.reason === "downgrade_wait_cache_preserved") return "等待连续降档确认，保留缓存";
  if (tool.reason === "upgrade_only") return "只升不降，保留缓存";
  return tool.adopted ? String(advice(tool)?.reason ?? tool.reason) : "保守策略，保留现档";
}

/** What the automatic choice took for this turn, and why. */
export function AutoTierLine(props: { tool: ToolData }) {
  const choice = () =>
    advice(props.tool)?.mode === "effort" ? `思考 ${String(props.tool.selected_effort)}` : String(props.tool.selected);
  return <p class="fold-line auto-tier">{`自动 · ${choice()}（${reason(props.tool)}）`}</p>;
}
