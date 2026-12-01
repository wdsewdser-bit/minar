import { createSignal, onMount, Show } from 'solid-js';
import { formatDurationInput, parseDurationInput, type CacheKeepaliveConfig } from './cacheKeepaliveCore.ts';
import { Toggle } from './ui.tsx';

/** 提示缓存保活：功能不变，样式融入设置卡片 / Prompt-cache keepalive settings in the shared card style. */
export function CacheKeepaliveSettings(props:{load?:()=>Promise<CacheKeepaliveConfig>;save?:(config:CacheKeepaliveConfig)=>Promise<CacheKeepaliveConfig>}) {
 const [config,setConfig]=createSignal<CacheKeepaliveConfig>();const [overrides,setOverrides]=createSignal('');const [intervalDraft,setIntervalDraft]=createSignal('');const [error,setError]=createSignal('');const [busy,setBusy]=createSignal(false);const [saved,setSaved]=createSignal(false);
 const syncFromConfig=(c:CacheKeepaliveConfig)=>{setConfig(c);setIntervalDraft(formatDurationInput(c.keepalive_interval_secs));setOverrides(JSON.stringify({providers:c.providers,models:c.models,provider_keepalive_intervals:c.provider_keepalive_intervals??{},model_keepalive_intervals:c.model_keepalive_intervals??{},provider_max_idle_keepalives:c.provider_max_idle_keepalives,model_max_idle_keepalives:c.model_max_idle_keepalives},null,2));};
 const load=async()=>{try{if(props.load){syncFromConfig(await props.load());}}catch(e){setError(String(e));}};
 onMount(()=>void load());
 const save=async()=>{if(!props.save||!config())return;setBusy(true);setError('');setSaved(false);try{const parsedIv=parseDurationInput(intervalDraft(),{min:30,max:604799});if(!parsedIv.ok){setError(parsedIv.error);return;}const extra=JSON.parse(overrides());const c=await props.save({...config()!,keepalive_interval_secs:parsedIv.value,...extra});syncFromConfig(c);setSaved(true);}catch(e){setError(String(e));}finally{setBusy(false);}};
 return <section class="keepalive">
  <h3 class="group-h">提示缓存保活</h3>
  <Show when={config()} fallback={<p class="muted">{error()||'正在读取服务端设置…'}</p>}>{c=><div class="card">
   <div class="row"><div class="row-l"><div>开启空闲保活</div><div class="row-d">空闲时按 TTL 发极小请求续住提示缓存；后台任务运行时主会话次数不限（0 仍关闭），任务结束后重新计数。</div></div>
    <Toggle label="开启空闲保活" checked={c().enabled} onChange={v=>setConfig({...c(),enabled:v})}/></div>
   <div class="row"><div class="row-l"><div>主会话次数上限</div><div class="row-d">默认 1，0 = 关闭</div></div>
    <input class="num" aria-label="主会话次数上限" type="number" min="0" max="10000" value={c().max_idle_keepalives} onInput={e=>setConfig({...c(),max_idle_keepalives:Number(e.currentTarget.value)})}/></div>
   <div class="row"><div class="row-l"><div>每个子代理次数上限</div><div class="row-d">默认 1</div></div>
    <input class="num" aria-label="每个子代理次数上限" type="number" min="0" max="10000" value={c().subagent_max_idle_keepalives} onInput={e=>setConfig({...c(),subagent_max_idle_keepalives:Number(e.currentTarget.value)})}/></div>
   <div class="row"><div class="row-l"><div>全局保活间隔</div><div class="row-d">留空按 TTL 自动计算；下限 30 秒，支持 5m / 1h / 秒数（若 ≥ 对应 TTL 则回退自动）</div></div>
    <input class="ctx-win-input" aria-label="全局保活间隔" type="text" placeholder="自动" value={intervalDraft()} onInput={e=>setIntervalDraft(e.currentTarget.value)}/></div>
   <details class="advanced inner"><summary>供应商 / 模型 TTL、间隔与次数覆盖（JSON）</summary>
    <div class="row stack">
     <div class="row-d">TTL 秒数：0 = 关闭、300 = 5 分钟、3600 = 1 小时，也可填自定义秒数；模型覆盖优先于供应商。例：providers: {"{\"anthropic\":300}"}；models: {"{\"chatgpt\":{\"模型ID\":3600}}"}。完整字段见 docs/cache-keepalive.md。</div>
     <textarea aria-label="供应商/模型 TTL 和次数覆盖" class="code-input" rows={10} value={overrides()} onInput={e=>setOverrides(e.currentTarget.value)}/>
    </div>
   </details>
   <div class="row"><span class="muted">{saved()?'已保存':'修改后点保存才生效'}</span><span class="spacer"/><button type="button" class="btn-primary btn-sm" disabled={busy()} onClick={()=>void save()}>{busy()?'保存中…':'保存保活设置'}</button></div>
   <Show when={error()}><p class="inline-alert" role="alert">{error()}</p></Show>
  </div>}</Show>
 </section>;
}
