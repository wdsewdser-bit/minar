import {For,Show} from "solid-js";
import type {DurableEvent} from "./types.ts";
export function toolActivity(events:DurableEvent[]) {
 const calls=new Map<string,Record<string,unknown>>();
 for(const e of events)if(e.type==="tool.state"&&typeof e.data.call_id==="string")calls.set(e.data.call_id,{...calls.get(e.data.call_id),...e.data});
 return [...calls.values()];
}
export function ToolActivity(props:{events:DurableEvent[]}) {
 return <section aria-label="工具调用 / Tool activity"><For each={toolActivity(props.events)}>{tool=><details class="tool-card"><summary>{String(tool.name??"tool")} · {String(tool.state??"running")}</summary><Show when={tool.rationale}><p>{String(tool.rationale)}</p></Show><pre>{String(tool.output??tool.error??"等待工具结果 / Waiting for result")}</pre><Show when={tool.output_truncated}><p>显示摘要，完整输出保存在工具记录中 / Preview truncated</p></Show></details>}</For></section>;
}
