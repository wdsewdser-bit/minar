import { createSignal, onMount, Show } from 'solid-js';
import type { CacheKeepaliveConfig } from './cacheKeepaliveCore.ts';
export function CacheKeepaliveSettings(props:{load?:()=>Promise<CacheKeepaliveConfig>;save?:(config:CacheKeepaliveConfig)=>Promise<CacheKeepaliveConfig>}) {
 const [config,setConfig]=createSignal<CacheKeepaliveConfig>();const [overrides,setOverrides]=createSignal('');const [error,setError]=createSignal('');const [busy,setBusy]=createSignal(false);
 const load=async()=>{try{if(props.load){const c=await props.load();setConfig(c);setOverrides(JSON.stringify({providers:c.providers,models:c.models,provider_max_idle_keepalives:c.provider_max_idle_keepalives,model_max_idle_keepalives:c.model_max_idle_keepalives},null,2));}}catch(e){setError(String(e));}};
 onMount(()=>void load());
 const save=async()=>{if(!props.save||!config())return;setBusy(true);setError('');try{const extra=JSON.parse(overrides());const c=await props.save({...config()!,...extra});setConfig(c);}catch(e){setError(String(e));}finally{setBusy(false);}};
 return <section><h3>提示缓存保活</h3><Show when={config()} fallback={<p>{error()||'正在读取服务端设置…'}</p>}>{c=><>
 <label><input type="checkbox" checked={c().enabled} onChange={e=>setConfig({...c(),enabled:e.currentTarget.checked})}/>开启空闲保活</label>
 <p><label>主会话次数上限（默认1，0=关闭） <input type="number" min="0" max="10000" value={c().max_idle_keepalives} onInput={e=>setConfig({...c(),max_idle_keepalives:Number(e.currentTarget.value)})}/></label></p>
 <p><label>每个子代理次数上限（默认1） <input type="number" min="0" max="10000" value={c().subagent_max_idle_keepalives} onInput={e=>setConfig({...c(),subagent_max_idle_keepalives:Number(e.currentTarget.value)})}/></label></p>
 <p>TTL 秒数：0=关闭、300=5m、3600=1h，也可填自定义秒数。模型覆盖优先于供应商。后台任务运行时，主会话次数不限（0 仍关闭），任务结束后重新计数。</p>
 <label>供应商/模型 TTL 和次数覆盖（JSON）<textarea rows={10} value={overrides()} onInput={e=>setOverrides(e.currentTarget.value)}/></label>
 <p><small>例：providers: {"{\"anthropic\":300}"}；models: {"{\"chatgpt\":{\"模型ID\":3600}}"}。完整字段见 docs/cache-keepalive.md。</small></p>
 <button type="button" disabled={busy()} onClick={()=>void save()}>保存保活设置</button><Show when={error()}><p role="alert">{error()}</p></Show>
 </>}</Show></section>;
}
