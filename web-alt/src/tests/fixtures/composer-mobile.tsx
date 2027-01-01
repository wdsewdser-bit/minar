import { createSignal } from 'solid-js'
import { render } from 'solid-js/web'
import '../../styles/app.css'
import { ComposerDock } from '../../components/ComposerDock.tsx'
import { ThemeProvider } from '../../theme/useTheme.tsx'
import type { MinarController, SessionMeta } from '../../kernel/store.ts'
import type { AutoTierSelection } from '../../protocol/types.ts'
import { normalizeFeatures } from '../../../../web/src/state/features.ts'

const [draft,setDraft] = createSignal('')
const modelId = 'gpt-6.3-astra'
const pool = [{provider_id:'chatgpt',model_id:modelId,enabled:true,default_thinking:'medium',
  supported_thinking_levels:['off','low','medium','high','xhigh','max'],display_name:'GPT-6.3 Astra Mock Model With Extremely Long Preview Display Name'}]
const provider = {provider_id:'chatgpt',kind:'chatgpt',available:true,models:[modelId],checked_at_ms:1,
  thinking_capabilities:{[modelId]:{native_persistent:true,native_persistent_tier:true,effort_levels:['off','low','medium','high','xhigh','max']}}}
const relay={...provider,provider_id:'relay',kind:'responses',
  thinking_capabilities:{[modelId]:{responses_persistent:true,effort_levels:['off','low','medium','high','xhigh','max']}}}
const relayPool={...pool[0],provider_id:'relay',display_name:'GPT-6.3 Astra Responses'}
const selection: AutoTierSelection = {tier_auto:false,effort_auto:false,baseline_tier:'med',baseline_effort:'medium'}
const now=Date.now()
const contextUsage={context_tokens:64_000,context_window:64_000,used_percent:100,
  source:'reported_canonical',provider_id:'chatgpt',model_id:modelId,observed_at_ms:now}
const usageSnapshot={context_usage:contextUsage,turn_running:true,cache_status:'warm',cache_expires_at_ms:now+3_000_000,
  session_usage:{input_tokens:1_000_000,uncached_input_tokens:0,output_tokens:42_000,
    cache_read_tokens:1_000_000,cache_hit_rate:1},
  current_provider:{provider_id:'chatgpt',provider_class:'subscription',quota_bucket_ids:['bucket-mock'],
    cache_only:false,selection_status:'ready'}}
const quotaBuckets=[{quota_bucket_id:'bucket-mock',provider_id:'chatgpt',label:'Mock quota',windows:[],
  five_hour:{used_percent:95,reset_at_ms:now+95*60_000,observed_at_ms:now},
  weekly:{used_percent:99,reset_at_ms:now+6*86_400_000,observed_at_ms:now}}]
const initial={session_id:'s1',title:'Mock only',archived:false,activeRunId:null,policyId:'default',
  baselineTier:'med',activeTier:'med',model:modelId,explicitModel:'chatgpt/'+modelId,
  thinking:'persistent',autoTierSelection:selection,ultra:false,contextUsage,subagentCount:2,hasSessionConstraint:false} as SessionMeta
const [meta,setMeta] = createSignal(initial)
const [decision,setDecision] = createSignal({auto_tier:true,auto_tier_mode:'effort'})
const calls: unknown[]=[]
const controller = {
  store:{connection:()=>({status:'connected',device:{id:'fake',scopes:['send','read','manage']}}),
    activeSessionId:()=> 's1',session:()=>({meta,contextUsage:()=>contextUsage}),tiers:()=>['low','med','high','xhigh'].map(tier=>({tier,primary:pool[0]})),
    availableModels:()=>[...pool,relayPool],cacheTtl:()=>({remainingMs:240000,observedAtMs:Date.now()}),quotaBuckets:()=>quotaBuckets,
    getRawSession:()=>({thinkingByModel:{}}),features:()=>normalizeFeatures({})},
  canCall:()=>true,providers:()=>[provider,relay],refreshUsage:async()=>{},refreshProviders:async()=>{},
  checkProvider:async()=>{},sending:()=>false,lastRevertUndo:()=>null,
  decisionSettings:decision,usageSnapshot:()=>usageSnapshot,lifetimeUsage:()=>({totals:{total_tokens:{tokens:1042000,reported_attempts:3}},coverage:{total:3},cost:{usd:1.25,reported_attempts:3}}),subagentsBySession:()=>({s1:[]}),
  globalContextWindow:()=>64000,systemHealth:()=>null,warmDecision:()=>{},
  updateSession:async(sid:string,patch:Record<string,unknown>)=>{
    calls.push(['update',sid,patch])
    setMeta(prev=>({...prev,...('thinking' in patch?{thinking:patch.thinking}:{}),...('ultra' in patch?{ultra:patch.ultra}:{}),
      ...('policy_id' in patch?{policyId:patch.policy_id}:{}),...('baseline_tier' in patch?{baselineTier:patch.baseline_tier}:{}),
      ...('auto_tier_selection' in patch?{autoTierSelection:patch.auto_tier_selection}:{})} as SessionMeta))
  },
  sendMessage:async(opts:{onClear:()=>void,text:string,delivery:string})=>{calls.push(['send',opts.text,opts.delivery]);opts.onClear();return true},
  interruptTurn:async()=>{calls.push(['stop']);setMeta(prev=>({...prev,activeRunId:null}));return {status:'requested'}},
} as unknown as MinarController
Object.assign(window,{mockCalls:calls,mockRun:(running:boolean)=>setMeta(prev=>({...prev,activeRunId:running?'r1':null})),
  mockConstraints:(hasSessionConstraint:boolean)=>setMeta(prev=>({...prev,hasSessionConstraint})),mockArchive:(archived:boolean)=>setMeta(prev=>({...prev,archived,activeRunId:null})),mockThinking:(thinking:SessionMeta['thinking'])=>setMeta(prev=>({...prev,thinking})),mockRelay:(on:boolean)=>setMeta(prev=>({...prev,explicitModel:(on?'relay':'chatgpt')+'/'+modelId,thinking:'medium'})),mockDecision:(mode:string)=>setDecision({auto_tier:true,auto_tier_mode:mode})})
render(()=><ThemeProvider initialPalette="chatgpt" initialMode="dark" persist={false}>
  <div class="flex h-[100dvh] w-full min-w-0 flex-col justify-end overflow-hidden">
    <ComposerDock controller={controller} draft={draft} setDraft={setDraft}
      onOpenConstraints={()=>calls.push(['constraints'])} onOpenAgentsTab={()=>calls.push(['agents'])}
      onOpenContextTab={()=>calls.push(['context'])} onOpenModelsSettings={()=>calls.push(['models-settings'])} />
  </div>
</ThemeProvider>,document.getElementById('root')!)
