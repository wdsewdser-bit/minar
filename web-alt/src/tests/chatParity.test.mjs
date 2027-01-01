import assert from 'node:assert/strict'
import { test } from 'node:test'
import { ComposerDrafts } from '../../../web/src/features/composer/composerDrafts.ts'
import { evaluateAwayNotification } from '../../../web/src/app/awayNotify.ts'
import { autoThinkingReason, sessionThinkingChoices } from '../protocol/features/providers/providerStatus.ts'

test('session choices expose Persistent only with native or Responses Astra adapter capability', () => {
  const model = 'gpt-6.3-astra'
  const p = { provider_id:'chatgpt', kind:'chatgpt', available:true, models:[model],
    thinking_capabilities:{ [model]: { effort_levels:['medium','max'], native_persistent:true } } }
  assert.deepEqual(sessionThinkingChoices(p,model), ['medium','max','persistent'])
  for (const candidate of [{...p,available:false}, {...p,provider_id:'relay'}, {...p,kind:'openai'},
    {...p,thinking_capabilities:{[model]:{effort_levels:['medium','max']}}}]) {
    assert.ok(!sessionThinkingChoices(candidate,model).includes('persistent'))
  }
  assert.ok(!sessionThinkingChoices(p,'gpt-6.2-astra').includes('persistent'))
  const relay={...p,provider_id:'relay',kind:'responses',
    thinking_capabilities:{[model]:{effort_levels:['medium','max'],responses_persistent:true}}}
  assert.deepEqual(sessionThinkingChoices(relay,model),['medium','max','persistent'])
  assert.ok(!sessionThinkingChoices({...relay,kind:'chat'},model).includes('persistent'))
  const claude = { provider_id:'claude',kind:'claude',available:true }
  assert.ok(autoThinkingReason(claude,'claude-sonnet-5-6'))
})

test('home draft moves into new session; per-session revisions do not lose a newer edit on ACK', () => {
  const db = new Map()
  const storage = { getItem:key=>db.get(key)??null, setItem:(key,val)=>db.set(key,val), removeItem:key=>db.delete(key) }
  const drafts = new ComposerDrafts()
  drafts.bind(storage,'epoch','device',()=>{})
  drafts.set(undefined,'starter prompt')
  assert.equal(drafts.get(undefined),'starter prompt')
  assert.equal(drafts.moveUnassigned('s1'),true)
  assert.equal(drafts.get('s1'),'starter prompt')
  drafts.enableLocal(true)
  const sent = drafts.capture('s1',[])
  drafts.submitting(sent)
  drafts.set('s1','newer text')
  drafts.set('s2','different session')
  drafts.confirm(sent,()=>assert.fail('unexpected attachment'))
  drafts.flush()
  assert.equal(drafts.get('s1'),'newer text')
  assert.equal(drafts.get('s2'),'different session')
  assert.equal([...db.values()].some(v=>v.includes('newer text')),true)
  drafts.clearOwner()
  assert.equal(drafts.get('s1'),'')
  assert.equal(db.size,0)
})

test('background result notification requires hidden page, opt-in, and granted permission', () => {
  const event = { type:'run.finished',stream_id:'s1',data:{status:'completed'} }
  const input = {event,hidden:true,notifyEnabled:true,permission:'granted',sessionTitle:'Test'}
  assert.equal(evaluateAwayNotification(input)?.shouldNotify,true)
  assert.equal(evaluateAwayNotification({...input,hidden:false})?.shouldNotify,false)
  assert.equal(evaluateAwayNotification({...input,notifyEnabled:false})?.shouldNotify,false)
  assert.equal(evaluateAwayNotification({...input,permission:'denied'})?.shouldNotify,false)
  assert.equal(evaluateAwayNotification({...input,event:{...event,data:{status:'cancelled'}}}),null)
})
