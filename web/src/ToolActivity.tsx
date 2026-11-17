import {For,Show,createSignal,onMount,onCleanup} from "solid-js";
import {ToolImages} from "./ToolImages.tsx";
import {isFoldOpen,setFoldOpen} from "./uiCore.ts";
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

const STATE_LABELS:Record<string,string>={running:"进行中",completed:"完成",failed:"失败",skipped:"已跳过",cancelled:"已取消",pending:"等待中"};
const stateLabel=(state:unknown)=>STATE_LABELS[String(state??"running")]??String(state??"running");

function subagentSummary(tool:Record<string,unknown>):string {
  const parts:string[]=[];
  if(typeof tool.tier==="string")parts.push(tool.tier);
  if(typeof tool.model==="string"&&tool.model.length>0)parts.push(tool.model);
  if(tool.automatic===true)parts.push(tool.trigger==="prefetch"||String(tool.trigger_reason??"").includes("预取")?"预取调查":"防滑坡");
  parts.push(stateLabel(tool.state));
  return parts.join(" · ");
}

function usageLabel(usage:unknown):string|null {
  if(!usage||typeof usage!=="object")return null;
  const u=usage as Record<string,unknown>;
  const input=typeof u.input_tokens==="number"?u.input_tokens:null;
  const output=typeof u.output_tokens==="number"?u.output_tokens:null;
  if(input===null&&output===null)return null;
  return `用量：输入 ${input??0} · 输出 ${output??0} tokens`;
}

/** 摘要行只取首个非空行 / One-line preview from the first non-empty line. */
function firstLine(value:unknown):string {
  const line=String(value??"").split(/\r?\n/).map(l=>l.trim()).find(Boolean)??"";
  return line.length>90?line.slice(0,90)+"…":line;
}

/**
 * 每个工具 / 预取 / 子代理默认折叠成一行：状态、耗时、失败在摘要可见，展开保留全部细节 /
 * Each tool collapses to one line; running, failure and timing stay visible, details on expand.
 */
export function ToolActivity(props:{events:DurableEvent[]; onSkipPrefetch?:(callId:string)=>Promise<unknown>}) {
  const [now,setNow]=createSignal(Date.now());
  onMount(()=>{const id=setInterval(()=>setNow(Date.now()),250);onCleanup(()=>clearInterval(id));});
  const [skipError,setSkipError]=createSignal("");
  return <section class="tool-activity" aria-label="工具调用"><For each={toolActivity(props.events)}>{tool=>{
    if(tool.name==="tier") {
      const advice=tool.advice as Record<string,unknown> | undefined;
      const suffix=String(tool.reason).startsWith("api_unavailable")?"API 不可用，回退基准":tool.reason==="downgrade_wait_cache_preserved"?"等待连续降档确认，保留缓存":tool.reason==="upgrade_only"?"只升不降，保留缓存":tool.adopted?String(advice?.reason??tool.reason):"保守策略，保留现档";
      return <p class="fold-line auto-tier">{`自动 · ${advice?.mode==="effort"?`思考 ${String(tool.selected_effort)}`:String(tool.selected)}（${suffix}）`}</p>;
    }
    const isSubagent=tool.name==="subagent";
    const isPrefetch=tool.name==="prefetch";
    const isFailed=tool.state==="failed";
    const isRunning=String(tool.state??"running")==="running";
    if(isPrefetch&&tool.phase==="pass") return <p class="fold-line prefetch-pass"><span class="k">预取</span> <span class="s">{`不需要 · 决策 ${Number(tool.decision_api_ms??0)}ms`}</span></p>;
    const conclusion=isFailed?(tool.error??tool.output):(tool.output??tool.summary??tool.error);
    const usageText=isSubagent?usageLabel(tool.usage):null;
    const foldId=`tool:${String(tool.call_id??"")}`;
    const elapsed=()=>isPrefetch&&isRunning?Math.max(Number(tool.duration_ms??0),now()-Number(tool.started_at_ms??now())):Number(tool.duration_ms??0);
    const label=isPrefetch?"预取":isSubagent?"子代理":String(tool.name??"工具");
    const detail=isPrefetch?`${tool.phase==="agent"?"子代理调查":"本地定位"} · ${stateLabel(tool.state)}`:isSubagent?subagentSummary(tool):[stateLabel(tool.state),firstLine(tool.rationale)].filter(Boolean).join(" · ");
    const showTime=isPrefetch||typeof tool.duration_ms==="number";
    return <div class="fold-wrap">
    <details class={`fold tool-card${isSubagent?" subagent-card":""}${isFailed?" is-failed":""}${isRunning?" is-running":""}`} open={isFoldOpen(foldId)} onToggle={e=>setFoldOpen(foldId,e.currentTarget.open)}>
      <summary><span class="chev" aria-hidden="true"/><span class="k">{label}</span> <span class="s">{detail}</span><Show when={showTime}><span class="t">{`${elapsed()} ms`}</span></Show></summary>
      <div class="fold-body">
      <Show when={!isSubagent&&tool.rationale}><p>{String(tool.rationale)}</p></Show>
      <Show when={isSubagent&&(tool.trigger_reason||tool.brief)}>
        <div class="subagent-section subagent-trigger">
          <strong>触发原因</strong>
          <Show when={tool.trigger_reason}><p>{String(tool.trigger_reason)}</p></Show>
          <Show when={tool.brief}>
            <details class="nested">
              <summary>任务输入</summary>
              <pre>{String(tool.brief)}</pre>
            </details>
          </Show>
        </div>
      </Show>
      <Show when={isSubagent&&(typeof tool.duration_ms==="number"||usageText)}>
        <p class="subagent-meta">
          <Show when={typeof tool.duration_ms==="number"}><span>{`耗时 ${String(tool.duration_ms)} ms`}</span></Show>
          <Show when={usageText}><span>{typeof tool.duration_ms==="number"?` · ${usageText}`:usageText}</span></Show>
        </p>
      </Show>
      <Show when={isSubagent} fallback={<pre>{String(isPrefetch?(tool.reason??"定位中"):tool.output??tool.error??"等待工具结果")}</pre>}>
        <div class="subagent-section subagent-conclusion">
          <strong>{isFailed?"失败原因":"子代理结论"}</strong>
          <pre>{String(conclusion??"等待子代理结论")}</pre>
        </div>
      </Show>
      <ToolImages images={tool.images}/>
      <Show when={tool.output_truncated}><p class="muted">显示摘要，完整输出保存在工具记录中</p></Show>
      </div>
    </details>
    <Show when={isPrefetch&&tool.skippable===true&&props.onSkipPrefetch}><button type="button" class="btn-secondary btn-sm fold-action" onClick={()=>void props.onSkipPrefetch!(String(tool.call_id)).catch(()=>setSkipError("跳过失败，请重试"))}>跳过调查，继续本轮</button><Show when={skipError()}><p role="alert" class="warn-text">{skipError()}</p></Show></Show>
    </div>;
  }}</For></section>;
}
