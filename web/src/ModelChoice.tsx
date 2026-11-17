import { For, Show, createEffect } from "solid-js";
import { syncSelection } from "./interactionCore.ts";
import type { TierBindingTarget } from "./types.ts";
import { autoThinkingReason, modelChoices, modelOptionLabel, normalizeTarget, thinkingChoices, type ProviderStatus } from "./providerCore.ts";
export function ModelChoice(props: {target:TierBindingTarget; providers:ProviderStatus[]; disabled?:boolean; autoThinkingEnabled?:boolean;autoThinking?:boolean;thinkingBaseline?:TierBindingTarget["default_thinking"];onAutoThinking?:()=>void; onChange:(t:TierBindingTarget)=>void; onConfigure:()=>void; onRecheck:(id:string)=>Promise<void>}) {
  let providerSelect:HTMLSelectElement|undefined,modelSelect:HTMLSelectElement|undefined,thinkingSelect:HTMLSelectElement|undefined;
  createEffect(()=>{const target={...props.target};const thinking=props.autoThinkingEnabled&&props.autoThinking?"auto":target.default_thinking;props.providers.map(p=>p.models.join(","));queueMicrotask(()=>{if(providerSelect)syncSelection(providerSelect,target.provider_id);if(modelSelect)syncSelection(modelSelect,target.model_id);if(thinkingSelect)syncSelection(thinkingSelect,thinking);});});
  const selected = () => props.providers.find(p=>p.provider_id===props.target.provider_id);
  const models = () => modelChoices(selected());
  const levels = () => thinkingChoices(selected(),props.target.model_id);
  const remembered = new Map<string,TierBindingTarget>();
  const changeProvider = (id:string) => {
    remembered.set(props.target.provider_id,{...props.target});
    const p=props.providers.find(p=>p.provider_id===id);
    props.onChange(normalizeTarget(remembered.get(id) ?? {...props.target,provider_id:id,model_id:modelChoices(p)[0] ?? ""},p));
  };
  return <>
    <Show when={selected()}>{p=><><span class={p().available?"muted":"badge-warn"}>{p().reason}</span><button type="button" disabled={props.disabled} onClick={()=>void props.onRecheck(p().provider_id)}>重新检测 / Recheck</button></>}</Show>
    <Show when={props.providers.some(p=>p.available)} fallback={<span class="badge-warn">未配置 / Not configured <button type="button" onClick={props.onConfigure}>去配置供应商 / Configure providers</button></span>}>
      <select ref={providerSelect} aria-label="供应商 / Provider" disabled={props.disabled} value={props.target.provider_id} onChange={e=>changeProvider(e.currentTarget.value)}>
        <For each={props.providers}>{p=><option value={p.provider_id} disabled={!p.available}>{p.provider_id}{!p.available ? " — "+p.reason : ""}</option>}</For>
      </select>
      <Show when={!models().includes(props.target.model_id)}><span class="badge-warn">当前模型未验证 / Current model unverified</span></Show>
      <select ref={modelSelect} aria-label="模型 / Model" disabled={props.disabled || !selected()?.available} value={props.target.model_id} onChange={e=>props.onChange(normalizeTarget({...props.target,model_id:e.currentTarget.value},selected()))}>
        <option value="" disabled>选择模型 / Select model</option>
        <Show when={props.target.model_id && !models().includes(props.target.model_id)}><option hidden value={props.target.model_id}>{modelOptionLabel(props.target.model_id,selected())} · 当前保存值</option></Show>
        <For each={models()}>{m=><option value={m}>{modelOptionLabel(m,selected())}</option>}</For>
      </select>
      <Show when={selected()?.models_source==="fallback"}><span class="badge-warn">回退列表 / Fallback list</span></Show>
      <Show when={selected()?.models_error}>
        <label>未验证（拉取失败）/ Unverified (discovery failed)<input aria-label="未验证模型 / Unverified model" value={props.target.model_id} onChange={e=>props.onChange(normalizeTarget({...props.target,model_id:e.currentTarget.value},selected()))}/></label>
      </Show>
      <select ref={thinkingSelect} aria-label="思考强度 / Thinking" disabled={props.disabled || !selected()?.available} value={props.autoThinkingEnabled&&props.autoThinking?"auto":props.target.default_thinking} onChange={e=>e.currentTarget.value==="auto"?props.onAutoThinking?.():props.onChange({...props.target,default_thinking:e.currentTarget.value as TierBindingTarget["default_thinking"]})}>
        <Show when={props.autoThinkingEnabled}><option value="auto" disabled={!!autoThinkingReason(selected(),props.target.model_id)}>自动（基准 {props.thinkingBaseline??props.target.default_thinking}）</option></Show>
        <For each={levels()}>{t=><option value={t}>思考 / Thinking {t}</option>}</For>
      </select>
      <Show when={props.autoThinkingEnabled&&autoThinkingReason(selected(),props.target.model_id)}><span class="muted small">自动不可用：{autoThinkingReason(selected(),props.target.model_id)}</span></Show>
      <Show when={!selected()?.available}><span class="badge-warn">{selected()?.reason ?? "供应商未配置 / Provider not configured"} <button type="button" onClick={props.onConfigure}>供应商 / 账户</button></span></Show>
    </Show>
  </>;
}
