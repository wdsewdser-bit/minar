import {render} from 'solid-js/web'
import '../../styles/app.css'
import {TimelinePane} from '../../components/TimelinePane.tsx'
import {createMinarController, createMinarStore} from '../../kernel/store.ts'
import type {DurableEvent} from '../../protocol/types.ts'
import {ThemeProvider} from '../../theme/useTheme.tsx'

const store=createMinarStore()
store.dispatch({type:'session.directory_synced',items:[{
 session_id:'s',title:'Streaming regression',workspace_id:'w',workspace_path:'C:/demo',
 archived:false,pending_count:0,last_seq:'0',policy_id:'default',baseline_tier:'high',active_tier:'high',ultra:false
}]})
store.dispatch({type:'session.select',sessionId:'s'})
let seq=0,rev=0
function event(type:string,data:Record<string,unknown>,runId:string) {
 const n=String(++seq)
 store.dispatch({type:'event.received',event:{
  type,data,run_id:runId,seq:n,gseq:n,event_id:'e'+n,stream_id:'s',at_ms:Date.now()
 } as DurableEvent})
}
for(let i=0;i<18;i++){
 const run='old-'+i
 event('input.enqueued',{input_id:'i'+i,message_id:'u'+i,text:'History prompt '+i},run)
 event('run.started',{input_ids:['i'+i],model:'mock'},run)
 event('message.finalized',{message_id:'u'+i,role:'user',text:'History prompt '+i},run)
 event('message.part',{message_id:'a'+i,kind:'text',text:('History line '+i+'\n\n').repeat(4)},run)
 event('message.finalized',{message_id:'a'+i,role:'assistant',text:('History line '+i+'\n\n').repeat(4)},run)
 event('run.finished',{status:'succeeded'},run)
}
event('input.enqueued',{input_id:'i-live',message_id:'u-live',text:'Stream prompt'},'r-live')
event('run.started',{input_ids:['i-live'],model:'mock'},'r-live')
event('message.finalized',{message_id:'u-live',role:'user',text:'Stream prompt'},'r-live')
let reasoning=''
function snapshot(part:string,tokens?:number,text=''){
 reasoning+=part
 store.dispatch({type:'stream.snapshot',block:{session_id:'s',message_id:'a-live',role:'assistant',rev:String(++rev),text,reasoning,thinking_tokens:tokens}})
}
function commit(part:string,kind='reasoning'){
 event('message.part',{message_id:'a-live',kind,text:part,step_id:'step'},'r-live')
}
Object.assign(window,{streamMock:{snapshot,commit,tool(){
 event('tool.state',{call_id:'mock-tool',name:'read',state:'completed',output:'Synthetic result'},'r-live')
},finish(){
 event('message.finalized',{message_id:'a-live',role:'assistant',text:'Done',reasoning},'r-live')
 event('run.finished',{status:'succeeded'},'r-live')
}}})
const controller=createMinarController({store})
render(()=><ThemeProvider initialMode="dark" initialPalette="chatgpt" persist={false}>
 <div class="h-[100dvh] flex flex-col"><TimelinePane controller={controller}/></div>
</ThemeProvider>,document.getElementById('root')!)
