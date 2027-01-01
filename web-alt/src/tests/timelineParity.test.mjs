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
