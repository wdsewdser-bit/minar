import assert from 'node:assert/strict'
import {test} from 'node:test'
import {timelineNoticeText} from '../components/timelineNotice.ts'
test('known quota notices translate decimal percentages and preserve English originals',()=>{
 for (const ready of ['another account ready','another account is ready']) {
  const en=`Subscription: 5-hour quota 92.0% used; ${ready}, the work goes on.`
  assert.equal(timelineNoticeText(en,'zh'),'订阅额度提醒：5 小时额度已用 92.0%，有备用账号，任务不暂停。')
  assert.equal(timelineNoticeText(en,'en'),en)
 }
})

test('authored wrap-up notices receive a concise localized header without changing English/raw',()=>{
 const en='[Harness] Quota notice: the five-hour quota is 95.0% used and resets in about 80 minutes. Finish only the step you are in.'
 assert.match(timelineNoticeText(en,'zh'),/额度收尾.*95.0%.*80 分钟/)
 assert.equal(timelineNoticeText(en,'en'),en)
})
import {withdrawInput} from '../protocol/features/timeline/withdrawInput.ts'
test('withdrawal only confirms the exact matching cancelled input ACK',async()=>{
 assert.equal(await withdrawInput({mutate:async()=>({input_id:'i1',status:'cancelled'})},'s','i1'),'cancelled')
 assert.equal(await withdrawInput({mutate:async()=>({input_id:'other',status:'cancelled'})},'s','i1'),'unconfirmed')
 assert.equal(await withdrawInput({mutate:async()=>({input_id:'i1',status:'unknown'})},'s','i1'),'unconfirmed')
 assert.equal(await withdrawInput({mutate:async()=>{throw new Error('transport')}},'s','i1'),'unconfirmed')
})

import {reduceState} from '../protocol/state/reducer.ts'
import {createInitialState} from '../protocol/state/selectors.ts'
import {buildTimelineRowsFromSession} from '../kernel/timelineModel.ts'
test('alternate timeline deduplicates failed and partial outcome with no fabricated reply',()=>{
 const reason='protocol error: Request blocked. (invalid_request_error)'
 const placeholder='(The last turn failed and is not finished.)'
 for(const [name,text] of [['empty',''],['placeholder',placeholder],['real_partial','Real partial answer'],['tool_committed',placeholder]]){
  const events=[]
  const ev=(type,data,run='r')=>{const n=String(events.length+1);events.push({event_id:'e'+n,gseq:n,seq:n,stream_id:'s',run_id:run,type,data,at_ms:Date.now()})}
  ev('input.enqueued',{input_id:'i',message_id:'u',role:'user',text:'test'},null)
  ev('run.started',{input_ids:['i']})
  ev('message.finalized',{message_id:'u',role:'user',text:'test',complete:true,finish:'stop'})
  if(name==='tool_committed'){
   ev('tool.state',{call_id:'c',name:'run_code',state:'completed',output:'Saved file'})
   ev('message.finalized',{message_id:'t',role:'tool',text:'Saved file',complete:true,finish:'stop'})
  }
  ev('message.finalized',{message_id:'a',role:'assistant',text,complete:false,finish:'partial'})
  ev('run.finished',{status:'failed',reason})
  let state=createInitialState()
  for(const event of events)state=reduceState(state,{type:'event.received',event})
  const session=state.sessions.s
  const visibleReason=session.messages.filter(m=>m.failureReason)
  assert.deepEqual(visibleReason.map(m=>m.role+'/'+m.status),[name==='real_partial'?'assistant/partial':name==='tool_committed'?'assistant/failed':'user/failed'],name)
  const timeline=buildTimelineRowsFromSession(session)
  const emitted=timeline.rows.filter(r=>r.kind==='turn').flatMap(r=>[...r.leadingNotices,...r.tailNotices])
  assert.ok(!emitted.includes(reason),name)
  assert.ok(!timeline.sessionNotices.includes(reason),name)
  assert.equal(session.messages.find(m=>m.message_id==='a')?.text,name==='real_partial'?'Real partial answer':'',name)
 }
})
