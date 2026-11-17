import {For,Show} from "solid-js";
import type {DurableEvent} from "./types.ts";

export function toolActivity(events:DurableEvent[]) {
  const calls=new Map<string,Record<string,unknown>>();
  for(const e of events) {
    if((e.type==="tool.state"||e.type==="subagent.started")&&typeof e.data.call_id==="string") {
      calls.set(e.data.call_id,{
        ...calls.get(e.data.call_id),
        ...(e.type==="subagent.started"?{name:"subagent"}:{}),
        ...e.data,
      });
    }
  }
  return [...calls.values()];
}

function subagentSummary(tool:Record<string,unknown>):string {
  const parts=["subagent"];
  if(typeof tool.tier==="string")parts.push(tool.tier);
  if(typeof tool.model==="string"&&tool.model.length>0)parts.push(tool.model);
  if(tool.automatic===true)parts.push("防滑坡");
  return `${parts.join(" · ")} · ${String(tool.state??"running")}`;
}

export function ToolActivity(props:{events:DurableEvent[]}) {
  return <section aria-label="工具调用 / Tool activity"><For each={toolActivity(props.events)}>{tool=>{
    const isSubagent=tool.name==="subagent";
    return <details class={isSubagent?"tool-card subagent-card":"tool-card"} open={isSubagent}>
      <summary>{isSubagent?subagentSummary(tool):`${String(tool.name??"tool")} · ${String(tool.state??"running")}`}</summary>
      <Show when={tool.rationale}><p>{String(tool.rationale)}</p></Show>
      <Show when={isSubagent&&tool.brief}><pre>{String(tool.brief)}</pre></Show>
      <Show when={isSubagent&&typeof tool.duration_ms==="number"}><p>{`耗时 / Duration: ${String(tool.duration_ms)} ms`}</p></Show>
      <pre>{String(tool.output??tool.error??"等待工具结果 / Waiting for result")}</pre>
      <Show when={tool.output_truncated}><p>显示摘要，完整输出保存在工具记录中 / Preview truncated</p></Show>
    </details>;
  }}</For></section>;
}
