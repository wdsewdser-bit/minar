import test from 'node:test';
import assert from 'node:assert/strict';
import { usageWindows, rateLimitWindow, mergeWindows } from '../quota.mjs';
import { ClaudeBridgeSession } from '../session.mjs';
test('usage projects percentages and ISO resets without retaining secrets',()=>{
 const w=usageWindows({token:'SECRET',rate_limits:{five_hour:{utilization:42,resets_at:'2030-01-01T00:00:00Z',token:'SECRET'},seven_day:{utilization:12,resets_at:null}}},123);
 assert.equal(w[0].used_percent,42);assert.equal(w[0].reset_at_ms,1893456000000);assert.equal(w[1].reset_at_ms,null);assert(!JSON.stringify(w).includes('SECRET'));assert.equal(w[0].observed_at_ms,123);
});
test('rate limit events use fractional utilization and epoch seconds',()=>{
 const w=rateLimitWindow({rateLimitType:'five_hour',utilization:0.8,resetsAt:10},456);assert.equal(w[0].used_percent,80);assert.equal(w[0].reset_at_ms,10000);
 assert.equal(mergeWindows(usageWindows({rate_limits:{seven_day:{utilization:10}}}),w).length,2);
 assert.deepEqual(rateLimitWindow({rateLimitType:'unknown',utilization:0.1}),[]);
});
test('active SDK queries usage proactively then keeps timestamped cache on failure',async()=>{
 const events=[];let calls=0;const q={
  usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET:async(opts)=>{assert.equal(opts.skipBehaviors,true);if(++calls>1)throw Error('SECRET');return {rate_limits_available:true,rate_limits:{five_hour:{utilization:35,resets_at:null}}};},
  async *[Symbol.asyncIterator](){yield {type:'system',subtype:'init',session_id:'quota-session'};yield {type:'rate_limit_event',rate_limit_info:{rateLimitType:'seven_day',utilization:0.2,resetsAt:100}};yield {type:'result',session_id:'quota-session',is_error:false,result:'ok',usage:{input_tokens:1,output_tokens:1}};},close(){}
 };
 const session=new ClaudeBridgeSession({emitEvent:e=>events.push(e),sdkQuery:()=>q,selfCheckFn:async()=>({checked_at:1,sdk:{available:true,version:'fixture',resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',warnings:[]})});
 await session.initialize({cwd:process.cwd(),model:'haiku'});const turn=await session.sendTurn({prompt:'test',streaming_input:true});await turn.completion;
 const quota=await session.queryUsage();assert.equal(calls,2);assert.equal(quota.windows.find(w=>w.id==='five_hour').used_percent,35);assert.equal(quota.windows.find(w=>w.id==='seven_day').used_percent,20);assert.equal(quota.stale,true);assert.equal(typeof quota.observed_at_ms,'number');assert(!JSON.stringify(events).includes('SECRET'));assert(!events.some(e=>e.event==='stream_message'&&e.data.type==='rate_limit_event'));await session.stop();
});
test('no active query is unknown and does not start a paid conversation',async()=>{
 const session=new ClaudeBridgeSession({emitEvent:()=>{}});assert.deepEqual(await session.queryUsage(),{windows:[],observed_at_ms:null,stale:true});
});
