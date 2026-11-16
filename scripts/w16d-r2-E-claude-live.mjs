// One real Haiku turn. No Fable, Opus, Sonnet, AGY or native paid API calls.
import fs from 'node:fs';import path from 'node:path';import {spawn,spawnSync} from 'node:child_process';import assert from 'node:assert/strict';import {Rpc} from './live-rpc.mjs';
const root=fs.mkdtempSync('D:/harness-tmp/w16d-r2-E-claude-');const exe=path.join(root,'harness.exe');fs.copyFileSync('D:/harness-target/debug/harness.exe',exe);
const base='http://127.0.0.1:18806';const delay=ms=>new Promise(r=>setTimeout(r,ms));
const target={provider_id:'claude-bridge',model_id:'claude-haiku-5-5',default_thinking:'low'};
fs.writeFileSync(path.join(root,'config.json'),JSON.stringify({schema_version:19,providers:[{id:'claude-bridge',kind:'claude-bridge',base_url:'cli://claude',api_key_env:'',models:['claude-haiku-5-5']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}]))}));
const out=fs.openSync(path.join(root,'server.log'),'w');const child=spawn(exe,['serve','--port','18806','--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{env:{...process.env,HARNESS_CLAUDE_EVENT_TRACE:path.join(root,'sdk-frame-kinds.jsonl')},stdio:['ignore',out,out]});let rpc;
try{
 for(let n=0;n<160;n++){try{if((await fetch(base+'/healthz')).ok)break;}catch{}await delay(250);}
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],18806);await rpc.connect();
 const status=await rpc.call('provider.check',{provider_id:'claude-bridge'});assert(status.available);assert(status.models.includes('claude-fable-5-2'));console.log(JSON.stringify({step:'discovered',models:status.models,supplemental:status.models_supplemental,source:status.models_source}));
 const session=await rpc.mutate('session.create',{workspace_id:'isolated',baseline_tier:'low',policy_id:'default'});await rpc.call('event.subscribe',{session_ids:[session.session_id],include_global:false,mode:'baseline'});
 await rpc.mutate('turn.send',{session_id:session.session_id,skip_prefetch:true,content:[{type:'text',text:'Think briefly about 17 times 19, then give the answer followed by twelve short numbered facts about prime numbers. Do not use tools.'}]});
 let terminal;
 for(let n=0;n<240;n++){terminal=rpc.notes.find(x=>x.method==='event'&&x.params?.type==='run.finished');if(terminal)break;await delay(500);}
 assert(terminal,'Haiku turn completion');assert.equal(terminal.params.data.status,'succeeded');
 const snapshots=rpc.notes.filter(x=>x.method==='stream.snapshot');const finalized=rpc.notes.filter(x=>x.method==='event'&&x.params?.type==='message.finalized'&&x.params?.data?.role==='assistant');
 assert(finalized.length);const actual=finalized.at(-1).params.data.actual_model;assert(actual,'actual SDK model must be persisted');
 const sequence=rpc.notes.filter(x=>x.method==='stream.snapshot'||x.method==='event'&&['message.finalized','run.started','run.finished'].includes(x.params?.type));fs.writeFileSync(path.join(root,'web-event-sequence.json'),JSON.stringify(sequence,null,2));
 const replayStart=rpc.notes.length;await rpc.call('event.subscribe',{session_ids:[session.session_id],include_global:false,mode:'baseline'});await delay(300);
 const replaySerialized=JSON.stringify(rpc.notes.slice(replayStart));assert(replaySerialized.includes(actual));
 const usage=await rpc.call('usage.get',{session_id:session.session_id});
 console.log(JSON.stringify({step:'haiku-live',actual,selected:'claude-haiku-5-5',liveSnapshots:snapshots.length,reasoningSnapshots:snapshots.filter(x=>x.params.reasoning).length,firstTextChars:snapshots[0]?.params.text?.length,finalTextChars:finalized.at(-1).params.data.text.length,cacheTtl:usage.cache_ttl_remaining_ms,root}));
 assert(snapshots.length>=2,'must observe multiple live revisions before finalization');
}finally{rpc?.close();spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{stdio:'ignore'});fs.closeSync(out);}
