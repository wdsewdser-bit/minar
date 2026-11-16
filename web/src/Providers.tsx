import { For, Show, createSignal } from "solid-js";
import type { ProviderStatus } from "./providerCore.ts";
export function Providers(props:{items:ProviderStatus[]; onCheck:(id:string)=>Promise<void>; onSave:(p:Record<string,unknown>)=>Promise<void>; onClose:()=>void}) {
 const [id,setId]=createSignal("");const [url,setUrl]=createSignal("");const [key,setKey]=createSignal("");const [kind,setKind]=createSignal("chat_completions");const [busy,setBusy]=createSignal("");const [error,setError]=createSignal("");
 const run=async(id:string,fn:()=>Promise<void>)=>{setBusy(id);setError("");try{await fn();}catch(e){setError(e instanceof Error?e.message:String(e));}finally{setBusy("");}};
 return <section class="settings-panel" aria-label="供应商 / 账户"><div class="panel-header"><h2>供应商 / 账户 · Providers / Accounts</h2><button onClick={props.onClose}>返回 / Back</button></div>
 <p>原生 API 直连上游，不经过 CPA。密钥只保存环境变量名。/ Native APIs connect directly; only key variable names are stored.</p>
 <Show when={error()}><div role="alert">{error()}</div></Show>
 <For each={props.items}>{p=><article class="card"><h3>{p.provider_id} · {p.conversation_status==="ready"?"可对话 / Chat verified":p.available?"可连通 · 对话待验证 / Reachable · Chat unverified":"不可用 / Unavailable"}</h3><p>{p.reason}</p><p>{p.base_url}</p><p>检测 / Checked: {p.checked_at_ms?new Date(p.checked_at_ms).toLocaleString():"检测中 / Checking"}</p>
 <Show when={p.api_key_env}><p>{p.api_key_env} · {p.key_set?"已设置 / Set":"未设置 / Missing"}</p></Show>
 <Show when={p.kind==="agy" || p.kind.startsWith("claude")}><p>{p.account ?? "账户未知 / Account unknown"}</p><p>请在电脑终端登录 / Log in on desktop: <code>{p.kind==="agy"?"agy login":"claude auth login"}</code>；退出 / Logout: <code>{p.kind==="agy"?"agy logout":"claude auth logout"}</code>，然后重新检测 / then recheck.</p></Show>
 <p>模型来源 / Models: {p.models_source==="fallback"?"回退列表 / Fallback list":p.models_source} · {p.models.join(", ")}</p>
 <Show when={p.models_supplemental?.length}><p>{p.models_supplemental?.join(", ")}：列表未收录，按已知可用加入</p></Show>
 <p>连通性 / Connectivity: {p.connectivity ?? "unchecked"} · 对话 / Chat: {p.conversation_status ?? "unverified"}</p>
 <Show when={p.last_error}><details><summary>对话失败原因 / Conversation error</summary><pre>{p.last_error}</pre></details></Show>
 <Show when={p.models_error}><details><summary>拉取详情 / Discovery details</summary><pre>{p.models_error}</pre></details></Show>
 <button disabled={!!busy()} onClick={()=>void run(p.provider_id,()=>props.onCheck(p.provider_id))}>{busy()===p.provider_id?"检测中 / Checking":"重新检测 / Recheck"}</button>
 <Show when={p.api_key_env}><button disabled={!!busy()} onClick={()=>{setId(p.provider_id);setUrl(p.base_url);setKey(p.api_key_env);setKind(p.kind);}}>编辑 / Edit</button></Show>
 </article>}</For>
 <form class="card" onSubmit={e=>{e.preventDefault();void run("save",()=>props.onSave({id:id(),kind:kind(),base_url:url(),api_key_env:key(),models:props.items.find(p=>p.provider_id===id())?.models ?? []}));}}><h3>添加 / 编辑原生 API · Add / Edit native API</h3>
 <label>供应商 ID / Provider ID<input required value={id()} onInput={e=>setId(e.currentTarget.value)} pattern="[A-Za-z0-9_-]+"/></label>
 <label>地址 / URL<input required type="url" value={url()} onInput={e=>setUrl(e.currentTarget.value)}/></label>
 <label>密钥环境变量名（不是密钥值）/ Key environment variable name<input required value={key()} onInput={e=>setKey(e.currentTarget.value)} pattern="[A-Za-z0-9_]+"/></label>
 <label>协议 / Protocol<select value={kind()} onChange={e=>setKind(e.currentTarget.value)}><option value="chat_completions">OpenAI chat</option><option value="responses">OpenAI responses</option><option value="deepseek">DeepSeek</option><option value="anthropic">Anthropic</option></select></label>
 <button disabled={!!busy()} type="submit">保存并检测、拉取模型 / Save, check & discover</button></form></section>;
}
