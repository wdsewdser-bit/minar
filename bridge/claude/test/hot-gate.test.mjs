import assert from 'node:assert/strict';
import test from 'node:test';
import { ClaudeBridgeSession } from '../session.mjs';

for (const scenario of ['release', 'timeout', 'early', 'terminate', 'early-terminal']) {
  test('keeper gate: ' + scenario, {timeout:3000}, async () => {
    const events = [];
    const nextBatch = Promise.withResolvers();
    const atNested = Promise.withResolvers();
    const parked = Promise.withResolvers();
    const batch = { session_id: 'native-fixture', tool_calls: [{ tool_use_id: 'one' }] };
    let decision, queries = 0;
    const session = new ClaudeBridgeSession({
      channel: 'sdk',
      selfCheckFn: async () => ({ preferred_transport: 'sdk' }),
      emitEvent(e) { events.push(e); if (e.event === 'hot_parked') parked.resolve(e); },
      sdkQuery: ({ options }) => (async function*() {
        queries++;
        yield {type:'system',subtype:'init',session_id:batch.session_id};
        await nextBatch.promise;
        const hook = options.hooks.PostToolBatch[0].hooks[0];
        assert.equal(options.hooks.PostToolBatch[0].timeout, undefined);
        assert.deepEqual(await hook({...batch,agent_id:'sdk-nested'}), {});
        atNested.resolve();
        decision = await hook(batch);
        if (decision.continue !== false) {
          assert.deepEqual(await hook(batch), {}, 'a released gate cannot fire twice');
        }
        yield {type:'result',subtype:'success',session_id:batch.session_id,
          stop_reason:'end_turn',is_error:false,usage:{ input_tokens:3,output_tokens:2 }};
      })(),
    });
    try {
      await session.initialize();
      const turn = await session.sendTurn({turn_id:'run-one',prompt:'Fixture',poll_quota:false});
      const params = {deploy_id:9,turn_id:'run-one'};
      assert.deepEqual(session.hotArm({...params,turn_id:'stale-turn'}),{armed:false});
      assert.deepEqual(session.hotArm(params),{armed:true,turn_id:'run-one'});
      assert.throws(() => session.hotCanFence(params), {code:'HOT_NOT_PARKED'});
      const early = scenario.startsWith('early');
      const terminal = scenario.includes('terminat') || scenario === 'early-terminal';
      const line = scenario === 'release' ? undefined : terminal ? 'recovery failed' : 'not switched: still old';
      if (early) session.hotRelease({...params,line},terminal);
      nextBatch.resolve();
      await atNested.promise;
      if (!early) {
        assert.equal((await parked.promise).turn_id, 'run-one');
        assert.equal(decision, undefined, 'the model cannot continue while parked');
        session.hotCanFence(params);
        assert.deepEqual(session.hotRelease({...params,line},terminal),{released:true});
      }
      await turn.completion;
      assert.equal(queries,1);
      assert.equal(events.filter(e=>e.event==='hot_parked').length, early?0:1);
      assert.deepEqual(decision,terminal ? {continue:false,stopReason:line}
        : line ? {hookSpecificOutput:{hookEventName:'PostToolBatch',additionalContext:line}} : {});
      assert.deepEqual(session.hotRelease(params),{released:false});
    } finally { nextBatch.resolve(); await session.stop(); }
  });
}

test('the fence drains a late window.observe and defers the next buffered observe until release', {timeout:3000}, async t => {
  const armed = Promise.withResolvers(), parked = Promise.withResolvers();
  const started = Promise.withResolvers(), firstReply = Promise.withResolvers();
  const yieldSecond = Promise.withResolvers(), secondYielded = Promise.withResolvers();
  const observed = [];
  t.mock.method(globalThis, 'fetch', async (url, {body}) => {
    assert.equal(url, 'http://fixture.invalid/window');
    const op = JSON.parse(body);
    if (op.op === 'observe') {
      observed.push(op.request);
      if (op.request === 'first') {
        started.resolve();
        await firstReply.promise;
      }
    }
    return Response.json({});
  });
  const msg = id => ({ type:'stream_event', session_id:'native-fixture', event:{
    type:'message_start',message:{id,model:'probe',usage:{input_tokens:1}} } });
  const session = new ClaudeBridgeSession({channel:'sdk',
    selfCheckFn: async () => ({preferred_transport:'sdk'}),
    emitEvent(e) { if (e.event === 'hot_parked') parked.resolve(); },
    sdkQuery: ({options}) => (async function*() {
      yield {type:'system',subtype:'init',session_id:'native-fixture'};
      await armed.promise;
      // Model the real SDK's independent iterator and callback dispatch.
      const hook = options.hooks.PostToolBatch[0].hooks[0]({session_id:'native-fixture'});
      await parked.promise;
      yield msg('first');
      await yieldSecond.promise;
      yield msg('late');
      secondYielded.resolve();
      await hook;
      yield {type:'result',subtype:'success',session_id:'native-fixture',stop_reason:'end_turn',
        is_error:false,usage:{input_tokens:1,output_tokens:1}};
    })(),
  });
  const params = {deploy_id:9};
  try {
    await session.initialize();
    const turn=await session.sendTurn({prompt:'fixture',poll_quota:false, mcp_servers:{
      harness:{env:{HARNESS_MCP_TOKEN:'test'}}},context_handoff:{
      endpoint:'http://fixture.invalid/window',nonce:'fixture',catalog_id:'fixture'}});
    assert.ok(session.hotArm(params).armed); armed.resolve();
    await started.promise;
    let fenced = false;
    const fence = session.hotFreeze(params).then(() => { fenced = true; });
    yieldSecond.resolve(); await secondYielded.promise;
    assert.equal(fenced,false,'the already admitted old-brain call is not durable yet');
    firstReply.resolve(); await fence;
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(observed,['first'],'late callback stays local without touching the old endpoint');
    session.hotRelease(params); await turn.completion;
    assert.deepEqual(observed,['first','late']);
  } finally { armed.resolve(); firstReply.resolve(); yieldSecond.resolve(); await session.stop(); }
});

test('waiting batch parks only after message_stop and exact SDK wait ID coverage', {timeout:3000}, async () => {
  const armed=Promise.withResolvers(), tools=Promise.withResolvers(), stop=Promise.withResolvers(),
    stopped=Promise.withResolvers(), release=Promise.withResolvers();
  const params={deploy_id:7, turn_id:'fixture-run'};
  const events=[];
  const session=new ClaudeBridgeSession({channel:'sdk',selfCheckFn:async()=>({preferred_transport:'sdk'}),
    emitEvent:e=>events.push(e), sdkQuery:()=> (async function*(){
      yield {type:'system',subtype:'init',session_id:'fixture-native'};
      await armed.promise;
      yield {type:'stream_event', event:{type:'message_start',message:{id:'fixture-msg'}}};
      yield {type:'assistant',message:{id:'fixture-msg',content:[
        {type:'tool_use',id:'left',name:'mcp__harness__write'},
        {type:'tool_use',id:'right',name:'mcp__harness__edit'}]}};
      tools.resolve();
      await stop.promise;
      yield {type:'stream_event', event:{type:'message_stop'}};
      stopped.resolve();
      await release.promise;
      yield {type:'result',subtype:'success',session_id:'fixture-native',is_error:false};
    })()});
  try {
    await session.initialize();
    const turn=await session.sendTurn({turn_id:'fixture-run',prompt:'Fixture',poll_quota:false});
    assert.ok(session.hotArm(params).armed);
    armed.resolve(); await tools.promise;
    const park=ids=>session.hotParkWait({...params,tool_use_ids:ids}).parked;
    assert.equal(park(['left','right']),false,'model stream still open');
    stop.resolve(); await stopped.promise;
    assert.equal(park(['left']),false,'another tool is not attached');
    assert.equal(park(['left','wrong']),false,'count is not identity');
    assert.equal(park(['right','left']),true);
    assert.equal(events.filter(e=>e.event==='hot_parked').length,1);
    await session.hotFreeze(params);
    session.hotRelease(params); release.resolve();
    await turn.completion;
  } finally {armed.resolve();stop.resolve();release.resolve();await session.stop();}
});
