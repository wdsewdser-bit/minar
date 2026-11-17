import test from 'node:test';
import assert from 'node:assert/strict';
import {createInitialState,reduceState,orderedTurnParts,currentQuotaBuckets} from '../src/stateCore.ts';
import type {DurableEvent,UsageResult} from '../src/types.ts';
const event=(seq:number,type:string,data:Record<string,unknown>):DurableEvent=>({event_id:String(seq),gseq:String(seq),seq:String(seq),stream_id:'s',type,at_ms:seq,data});
test('durable reasoning/text/tool/text stays ordered across replay and tool terminal updates',()=>{
 const events=[event(1,'message.part',{message_id:'m',kind:'reasoning',text:'think'}),event(2,'message.part',{message_id:'m',kind:'text',text:'before'}),event(3,'tool.state',{call_id:'t',state:'running'}),event(4,'tool.state',{call_id:'t',state:'completed'}),event(5,'message.part',{message_id:'m',kind:'text',text:'after'})];
 const parts=orderedTurnParts(events);assert.deepEqual(parts.map(p=>p.seq),['1','2','3','5']);assert.equal(parts[2].data.state,'completed');assert.deepEqual(orderedTurnParts([...events].reverse()),parts);
});
test('message thinking provenance, attachments and context are data-layer state',()=>{
 let state=createInitialState();
 for(const e of [event(1,'input.enqueued',{message_id:'u',text:'user original',attachments:[{id:'a',name:'x.txt'}]}),event(2,'message.finalized',{message_id:'m',role:'assistant',text:'answer',raw_thinking_tokens:0,thinking_status:'not_thought',order_source:'durable_parts',parts:[]}),event(3,'context.usage',{context_tokens:25,context_window:100,used_percent:25,source:'reported_canonical',provider_id:'p',model_id:'m',observed_at_ms:3})])state=reduceState(state,{type:'event.received',event:e});
 assert.equal(state.sessions.s.messages.find(m=>m.message_id==='m')?.thinkingStatus,'not_thought');assert.equal(state.sessions.s.messages.find(m=>m.message_id==='u')?.attachments?.[0].name,'x.txt');assert.equal(state.sessions.s.contextUsage?.used_percent,25);
});
test('current provider quota never defaults to AGY for other providers',()=>{
 const usage={quota_buckets:[{quota_bucket_id:'agy:gemini',provider_id:'agy',label:'AGY',windows:[]},{quota_bucket_id:'claude:weekly',provider_id:'claude-bridge',label:'Claude',windows:[]}],current_provider:{provider_id:'claude-bridge',provider_class:'claude-bridge',quota_bucket_ids:['claude:weekly'],cache_only:false,selection_status:'valid'},cache_ttl_remaining_ms:null} as UsageResult;
 assert.deepEqual(currentQuotaBuckets(usage).map(b=>b.quota_bucket_id),['claude:weekly']);usage.current_provider={provider_id:'api',provider_class:'custom_api',quota_bucket_ids:[],cache_only:true,selection_status:'valid'};assert.deepEqual(currentQuotaBuckets(usage),[]);
});
