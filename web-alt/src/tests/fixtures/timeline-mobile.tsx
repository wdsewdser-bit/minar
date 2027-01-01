import {createSignal,For} from 'solid-js'
import {render} from 'solid-js/web'
import '../../styles/app.css'
import {TimelineRowView} from '../../components/TimelineRows.tsx'
import {createMinarStore} from '../../kernel/store.ts'
import type {TimelineRow} from '../../kernel/timelineModel.ts'
import type {TimelineMessage} from '../../protocol/types.ts'
import {ThemeProvider} from '../../theme/useTheme.tsx'

const now=Date.now()
const m=(id:string,role:string,text:string,extra:Partial<TimelineMessage>={}):TimelineMessage=>({
 message_id:id,session_id:'s',role,text,finalized:true,seq:'1',at_ms:now,...extra})
const attachment={id:'a/mock',session_id:'s',name:'file.txt',blob:{media_type:'text/plain',bytes:500}}
const user=m('u','user','Normal user text MUST stay visible\n\n'+'Normal text '.repeat(12),{attachments:[attachment] as unknown as TimelineMessage['attachments']})
const notification=m('n','system_notification','[Harness] Quota notice: the five-hour quota is 95.0% used and resets in about 80 minutes. Finish only the step you are in.\n'+'Synthetic automatic instruction '.repeat(50))
const answer=m('a','assistant','| Name | Description | Amount | Model | Extra column |\n|---|---|---|---|---|\n| Long identifier | A really long description that must not cause single character wrapping | 10000000 | another-model | synthetic extra data |',
 {actualModel:'different-model',selectedModel:'selected-model',status:'partial',failureReason:'Synthetic failure reason',contentDeferred:true,reasoningDeferred:true,rawThinkingTokens:100})
const [rows,setRows]=createSignal<TimelineRow[]>([
 {kind:'user',id:'u',messageId:'u',message:user,turnNumber:1,queued:true,pinned:true,folded:false,delivery:{label:'Queued',cancelInputId:'i1'}},
 {kind:'notification',id:'n',messageId:'n',message:notification,notification:undefined,queued:false},
 {kind:'assistant',id:'a',messageId:'a',message:answer,cleanText:answer.text,squash:undefined,squashText:undefined,
    reasoningBlocks:[],reasoningPreview:'',pinned:true,folded:false,hasModelMismatch:true,runId:undefined,usage:undefined,quota:undefined}
])
const store=createMinarStore()
const [running,setRunning]=createSignal(true)
const [pinned,setPinned]=createSignal(new Set(['u','a']))
const calls:unknown[]=[]
Object.assign(window,{mockTimelineCalls:calls,mockTimelineRunning:setRunning})
render(()=><ThemeProvider initialMode="dark" initialPalette="chatgpt" persist={false}>
 <div class="h-[100dvh] min-w-0 w-full overflow-y-auto">
  <For each={rows()}>{row=><TimelineRowView row={row} sessionId="s" store={store} isSessionRunning={running}
   isMessagePinned={id=>pinned().has(id)} onTogglePin={(id,value)=>{calls.push(['pin',id,value]);setPinned(old=>{const s=new Set(old);value?s.add(id):s.delete(id);return s})}}
   onLoadDeferredTool={()=>{}} onLoadDeferredMessage={async(id,field)=>{
    calls.push(['load',id,field]);setRows(list=>list.map(r=>r.kind==='assistant'&&r.messageId===id?
      {...r,message:{...r.message,...(field==='text'?{contentDeferred:false,text:'Full loaded message'}:{reasoningDeferred:false,reasoning:'Full loaded reasoning'})},
      ...(field==='text'?{cleanText:'Full loaded message'}:{})}:r))
   }}
   onForkMessage={seq=>calls.push(['fork',seq])} onRevertMessage={target=>calls.push(['revert',target.messageId])}
   onCancelQueuedInput={async(id)=>{calls.push(['withdraw',id]);return 'cancelled'}} onSkipPrefetch={()=>{}} onContinueTurn={()=>{}} />}
  </For>
 </div>
</ThemeProvider>,document.getElementById('root')!)
