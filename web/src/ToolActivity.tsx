import {For,Show,createSignal,onMount,onCleanup} from "solid-js";
import type {DurableEvent} from "./types.ts";

export function toolActivity(events:DurableEvent[]) {
  const calls=new Map<string,Record<string,unknown>>();
  for(const e of events) {
    if(e.type==="tier.decision" && e.data.reason!=="explicit_selection") {
      calls.set(`tier-${String(e.data.input_id??e.gseq)}`,{name:"tier",...e.data});
    }
    if(e.type==="prefetch.timing"&&e.data.action==="pass") {
      const id=`prefetch-pass-${String(e.data.input_id??e.gseq)}`;
      calls.set(id,{name:"prefetch",phase:"pass",state:"completed",decision_api_ms:e.data.decision_api_ms});
    }
    if(
      (e.type==="prefetch.progress"||e.type==="tool.state"||e.type==="subagent.started"||e.type==="subagent.completed"||e.type==="subagent.failed")
      &&typeof e.data.call_id==="string"
    ) {
      const extra=
        e.type==="prefetch.progress"?{name:"prefetch"}:e.type==="subagent.started"?{name:"subagent"}
        :e.type==="subagent.completed"?{name:"subagent",state:"completed"}
        :e.type==="subagent.failed"?{name:"subagent",state:"failed"}
        :{};
      calls.set(e.data.call_id,{
        ...calls.get(e.data.call_id),
        ...extra,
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
  if(tool.automatic===true)parts.push(tool.trigger==="prefetch"||String(tool.trigger_reason??"").includes("预取")?"预取调查":"防滑坡");
  return `${parts.join(" · ")} · ${String(tool.state??"running")}`;
}

function usageLabel(usage:unknown):string|null {
  if(!usage||typeof usage!=="object")return null;
  const u=usage as Record<string,unknown>;
  const input=typeof u.input_tokens==="number"?u.input_tokens:null;
  const output=typeof u.output_tokens==="number"?u.output_tokens:null;
  if(input===null&&output===null)return null;
  return `用量 / Usage: in ${input??0} · out ${output??0}`;
}

export function ToolActivity(props:{events:DurableEvent[]; onSkipPrefetch?:(callId:string)=>Promise<unknown>}) {
  const [now,setNow]=createSignal(Date.now());
  onMount(()=>{const id=setInterval(()=>setNow(Date.now()),250);onCleanup(()=>clearInterval(id));});
  const [skipError,setSkipError]=createSignal("");
  return <section aria-label="工具调用 / Tool activity"><For each={toolActivity(props.events)}>{tool=>{
    if(tool.name==="tier") {
      const advice=tool.advice as Record<string,unknown> | undefined;
      const suffix=String(tool.reason).startsWith("api_unavailable")?"API 不可用，回退基准":tool.reason==="downgrade_wait_cache_preserved"?"等待连续降档确认，保留缓存":tool.reason==="upgrade_only"?"只升不降，保留缓存":tool.adopted?String(advice?.reason??tool.reason):"保守策略，保留现档";
      return <p class="muted small auto-tier">{`自动 · ${advice?.mode==="effort"?`思考 ${String(tool.selected_effort)}`:String(tool.selected)}（${suffix}）`}</p>;
    }
    const isSubagent=tool.name==="subagent";
    const isPrefetch=tool.name==="prefetch";
    const isFailed=tool.state==="failed";
    if(isPrefetch&&tool.phase==="pass") return <details class="tool-card prefetch-pass" style={{color:"var(--muted, #888)"}}><summary>{`预取 · 不需要 · 决策 ${Number(tool.decision_api_ms??0)}ms`}</summary></details>;
    const conclusion=isFailed?(tool.error??tool.output):(tool.output??tool.summary??tool.error);
    const usageText=isSubagent?usageLabel(tool.usage):null;
    return <details class={isSubagent?"tool-card subagent-card":"tool-card"} open={isSubagent}>
      <summary>{isPrefetch?`预取 · ${tool.phase==="agent"?"子代理调查":"本地定位"} · ${String(tool.state)} · ${tool.state==="running"?Math.max(Number(tool.duration_ms??0),now()-Number(tool.started_at_ms??now())):Number(tool.duration_ms??0)} ms`:isSubagent?subagentSummary(tool):`${String(tool.name??"tool")} · ${String(tool.state??"running")}`}</summary>
      <Show when={isPrefetch&&tool.skippable===true&&props.onSkipPrefetch}><button type="button" onClick={()=>void props.onSkipPrefetch!(String(tool.call_id)).catch(()=>setSkipError("跳过失败，请重试"))}>跳过调查，继续本轮</button><Show when={skipError()}><p role="alert">{skipError()}</p></Show></Show>
      <Show when={!isSubagent&&tool.rationale}><p>{String(tool.rationale)}</p></Show>
      <Show when={isSubagent&&(tool.trigger_reason||tool.brief)}>
        <div class="subagent-section subagent-trigger">
          <strong>触发原因 / Trigger</strong>
          <Show when={tool.trigger_reason}><p>{String(tool.trigger_reason)}</p></Show>
          <Show when={tool.brief}>
            <details>
              <summary>任务输入 / Task brief</summary>
              <pre>{String(tool.brief)}</pre>
            </details>
          </Show>
        </div>
      </Show>
      <Show when={isSubagent&&(typeof tool.duration_ms==="number"||usageText)}>
        <p class="subagent-meta">
          <Show when={typeof tool.duration_ms==="number"}><span>{`耗时 / Duration: ${String(tool.duration_ms)} ms`}</span></Show>
          <Show when={usageText}><span>{typeof tool.duration_ms==="number"?` · ${usageText}`:usageText}</span></Show>
        </p>
      </Show>
      <Show when={isSubagent} fallback={<pre>{String(isPrefetch?(tool.reason??"定位中"):tool.output??tool.error??"等待工具结果 / Waiting for result")}</pre>}>
        <div class="subagent-section subagent-conclusion">
          <strong>{isFailed?"失败原因 / Failure":"子代理结论 / Conclusion"}</strong>
          <pre>{String(conclusion??"等待子代理结论 / Waiting for subagent conclusion")}</pre>
        </div>
      </Show>
      <Show when={tool.output_truncated}><p>显示摘要，完整输出保存在工具记录中 / Preview truncated</p></Show>
    </details>;
  }}</For></section>;
}
