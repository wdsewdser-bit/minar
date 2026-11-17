// 18823 only; all data/auth/config temporary; every tier binds Haiku, never Sonnet.
import fs from 'node:fs';import os from 'node:os';import path from 'node:path';import net from 'node:net';import assert from 'node:assert/strict';import {spawn,spawnSync} from 'node:child_process';import {Rpc} from './live-rpc.mjs';
const port=18823,base='http://127.0.0.1:'+port;
await new Promise((resolve,reject)=>{const s=net.createServer();s.once('error',reject);s.listen(port,'127.0.0.1',()=>s.close(resolve));});
const root=fs.mkdtempSync(path.join(os.tmpdir(),'harness-decide-tier-')),exe=path.join(root,'harness.exe');fs.copyFileSync('D:/harness-wt-tier/target/debug/harness.exe',exe);
const target={provider_id:'claude-bridge',model_id:'claude-haiku-5-5',default_thinking:'off'};
fs.writeFileSync(path.join(root,'config.json'),JSON.stringify({schema_version:20,providers:[{id:'claude-bridge',kind:'claude-bridge',base_url:'cli://claude',api_key_env:'',models:['claude-haiku-5-5']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}])),decision_api:{prefetch_backend:'gemini',auto_tier:true,auto_tier_mode:'tier',timeout_ms:3000}}));
fs.mkdirSync(path.join(root,'data','workspaces','isolated'),{recursive:true});const log=fs.openSync(path.join(root,'server.log'),'w');const child=spawn(exe,['serve','--port',String(port),'--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{stdio:['ignore',log,log]});
const delay=ms=>new Promise(r=>setTimeout(r,ms));let rpc;const results=[];console.log('TEMP_ROOT='+root);
try {
 for(let i=0;i<240;i++){if(child.exitCode!==null)throw Error('server exited');try{if((await fetch(base+'/healthz')).ok)break;}catch{}if(i===239)throw Error('health timeout');await delay(250);}
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],port);await rpc.connect();assert((await rpc.call('provider.check',{provider_id:'claude-bridge'})).available);
 assert((await rpc.call('decision.get')).configured);
 async function create(tier,effort,automatic=false){const {session_id:sid}=await rpc.mutate('session.create',{workspace_id:'isolated',baseline_tier:tier,thinking:effort,title:'DECIDE-TIER',auto_tier_selection:{tier_auto:automatic,effort_auto:automatic,baseline_tier:tier,baseline_effort:effort}});await update(sid,{features_patch:{enable_prefetch:false,enable_anti_slump:false,enable_rationale:false}});await rpc.call('event.subscribe',{session_ids:[sid],include_global:false,mode:'baseline'});return sid;}
 async function update(sid,patch){const v=await rpc.call('session.get',{session_id:sid});return rpc.mutate('session.update',{session_id:sid,expected_seq:v.view_revision,patch});}
 async function turn(sid,text,kind='tier.decision'){
  const before=rpc.notes.length;await rpc.mutate('turn.send',{session_id:sid,content:[{type:'text',text}]});let events;
  for(let i=0;i<360;i++){events=rpc.notes.slice(before).filter(n=>n.method==='event'&&n.params.stream_id===sid).map(n=>n.params);if(events.some(e=>e.type==='run.finished'))break;await delay(500);}
  assert.equal(events.find(e=>e.type==='run.finished')?.data.status,'succeeded');const started=events.find(e=>e.type==='run.started');assert(started.data.model.includes('haiku'));
  const decisions=events.filter(e=>e.type==='tier.decision'||e.type==='tier.shadow');assert.equal(decisions.length,kind?1:0);
  const calls=events.filter(e=>e.type==='decision.completed'&&e.data.phase==='completed');assert.equal(calls.length,kind?1:0);
  const d=decisions[0]?.data;if(d){assert.equal(decisions[0].type,kind);assert(d.advice.direction||d.advice.confidence===null);assert(d.run_id===started.data.run_id);assert.equal(typeof d.switch_breaks_cache,'boolean');}
  const result={sid,decision:d,started:started.data,events};results.push(result);fs.writeFileSync(path.join(root,'results.json'),JSON.stringify(results,null,2));console.log(JSON.stringify({kind,decision:d,started:started.data}));return result;
 }
 const hello='你好。请只回复 OK，不调用工具。';
 const manual=await create('high','high',false);let m=await turn(manual,hello,null);assert.equal(m.started.tier,'high');assert.equal(m.started.thinking,'high');
 const {session_id:inherited}=await rpc.mutate('session.create',{workspace_id:'isolated',inherit_auto_selection:true});const inheritedView=await rpc.call('session.get',{session_id:inherited});assert.equal(inheritedView.auto_tier_selection.tier_auto,false);assert.equal(inheritedView.auto_tier_selection.baseline_tier,'high');
 const auto=await create('high','off',true);let a=await turn(auto,hello);assert.equal(a.decision.switch_breaks_cache,false);
 await update(auto,{baseline_tier:'high',thinking:'high'});a=await turn(auto,hello,null);assert.equal(a.started.tier,'high');assert.equal(a.started.thinking,'high');
 await rpc.mutate('decision.set',{config:{auto_tier_shadow:true}});a=await turn(auto,hello,'tier.shadow');assert.equal(a.started.tier,'high');assert.equal(a.decision.adopted,false);await rpc.mutate('decision.set',{config:{auto_tier_shadow:false,auto_tier_mode:'effort',tier_upgrade_threshold:0.5}});
 const effort=await create('med','off',true);
 const hard='请用三句话证明跨区域多租户账本在网络分区、消息重复和在线 schema 迁移同时发生时仍然守恒，并给出反例及恢复不变量。不要调用工具。';
 let changed=false;for(let probe=0;probe<4;probe++){a=await turn(effort,hard+' 独立验收消息 '+(probe+1));assert.equal(a.started.tier,'med');assert.equal(a.started.model,'claude-haiku-5-5');assert.equal(a.decision.advice.mode,'effort');if(a.started.thinking!=='off'){changed=true;break;}}assert(changed,'independent turns must include a real accepted effort change; never retry within one turn');
 const follow=await turn(effort,'继续。不要调用工具，只补充一句。');assert.equal(follow.started.tier,'med');
 await rpc.mutate('decision.set',{config:{api_key_env:'HARNESS_TIER_ACCEPTANCE_MISSING_KEY'}});a=await turn(effort,hello);assert.equal(a.decision.reason,'api_unavailable_baseline');assert.equal(a.started.thinking,'off');
 const q=spawnSync('python',['-I','-c',"import sqlite3,json,sys; c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True);print(json.dumps(c.execute('select run_id,request_key,model_id,cache_read,purpose from usage').fetchall()))",path.join(root,'data','database.sqlite')],{encoding:'utf8'});assert.equal(q.status,0,q.stderr);const usage=JSON.parse(q.stdout);assert(usage.every(u=>u[2].includes('haiku')));for(const r of results.filter(r=>r.decision))assert(usage.some(u=>u[0]===r.decision.run_id));const effortRows=results.filter(r=>r.sid===effort);const cacheReads=effortRows.map(r=>usage.find(u=>u[0]===r.started.run_id)?.[3]);assert(cacheReads[cacheReads.length-1]>0,'same-model low to off fallback must retain a nonzero cache read');fs.writeFileSync(path.join(root,'usage.json'),JSON.stringify(usage,null,2));console.log('CACHE_READS='+JSON.stringify(cacheReads));console.log('PASS isolated 18823 manual/auto/shadow/effort/fallback; '+usage.length+' Haiku usage rows');
} finally {rpc?.close();const stop=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{encoding:'utf8'});if(stop.status!==0&&child.exitCode===null)console.error(stop.stderr);fs.closeSync(log);}
