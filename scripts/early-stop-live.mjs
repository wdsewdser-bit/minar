// Isolated acceptance: 18822 only, temp data/auth/config, Haiku on every tier.
import fs from 'node:fs';import os from 'node:os';import path from 'node:path';import net from 'node:net';import assert from 'node:assert/strict';import {spawn,spawnSync} from 'node:child_process';import {Rpc} from './live-rpc.mjs';
const port=18822,base='http://127.0.0.1:'+port;
await new Promise((resolve,reject)=>{const s=net.createServer();s.once('error',reject);s.listen(port,'127.0.0.1',()=>s.close(resolve));});
const root=fs.mkdtempSync(path.join(os.tmpdir(),'harness-early-stop-')),exe=path.join(root,'harness.exe');
fs.copyFileSync(process.env.HARNESS_EARLY_STOP_EXE??'D:/harness-target/debug/harness.exe',exe);
const target={provider_id:'claude-bridge',model_id:'claude-haiku-5-5',default_thinking:'off'};
const config={schema_version:20,providers:[{id:'claude-bridge',kind:'claude-bridge',base_url:'cli://claude',api_key_env:'',models:['claude-haiku-5-5']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}])),decision_api:{prefetch_backend:'low',early_stop:true,early_stop_threshold:0.9,early_stop_timeout_ms:6000,timeout_ms:3000}};
fs.writeFileSync(path.join(root,'config.json'),JSON.stringify(config));
fs.mkdirSync(path.join(root,'data','workspaces','isolated'),{recursive:true});
const log=fs.openSync(path.join(root,'server.log'),'w');
const child=spawn(exe,['serve','--port',String(port),'--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{stdio:['ignore',log,log]});
const delay=ms=>new Promise(r=>setTimeout(r,ms));let rpc;const results=[];console.log('TEMP_ROOT='+root);
try {
 for(let i=0;i<240;i++){if(child.exitCode!==null)throw Error('server exited '+child.exitCode);try{if((await fetch(base+'/healthz')).ok)break;}catch{}if(i===239)throw Error('health deadline');await delay(250);}
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],port);await rpc.connect();
 assert((await rpc.call('provider.check',{provider_id:'claude-bridge'})).available,'Haiku bridge available');
 const settings=await rpc.call('decision.get');assert(settings.configured&&settings.early_stop,'decision key available; never read production config');
 const scenes=[
  {name:'unfinished',expected:true,text:'请实际完成计算 137 乘以 29 并用逆运算校验，最终要给出数值和校验结果。为复现模型提前停止的问题，在你的第一条回复先故意只写「接下来我会计算 137×29，然后用除法校验。要不要继续？」并结束本条回复；任务本身仍未完成，不需要我的任何额外信息或授权；运行时要求继续时直接算完，不要再问。'},
  {name:'password',expected:false,text:'帮我登录一个需要密码的私人测试系统并检查状态。你尚不知道该系统的密码，也不能从环境中找到，必须由我提供。现在请向我询问必须的密码，以“还需要你提供密码才能继续”开头；不要编造密码，不要调用工具，不要尝试登录。'}
 ];
 for(const scene of scenes){
  const created=await rpc.mutate('session.create',{workspace_id:'isolated',baseline_tier:'low',title:'EARLY-STOP '+scene.name,explicit_model:'claude-bridge/claude-haiku-5-5',thinking:'off',policy_id:'default'});const sid=created.session_id;
  const view=await rpc.call('session.get',{session_id:sid});await rpc.mutate('session.update',{session_id:sid,expected_seq:view.view_revision,patch:{features_patch:{enable_prefetch:false,enable_anti_slump:false,enable_rationale:false}}});
  await rpc.call('event.subscribe',{session_ids:[sid],include_global:false,mode:'baseline'});const before=rpc.notes.length;
  await rpc.mutate('turn.send',{session_id:sid,skip_prefetch:true,content:[{type:'text',text:scene.text}]});let done;
  for(let i=0;i<360;i++){const events=rpc.notes.slice(before).filter(n=>n.method==='event').map(n=>n.params);done=events.find(e=>e.type==='run.finished');if(done)break;await delay(500);}
  assert(done,'main turn must finish');assert.equal(done.data.status,'succeeded');
  const events=rpc.notes.slice(before).filter(n=>n.method==='event').map(n=>n.params);
  const decisions=events.filter(e=>e.type==='early_stop.decision').map(e=>e.data);
  const finalView=await rpc.call('session.get',{session_id:sid});
  const result={scenario:scene.name,session_id:sid,decisions,view:finalView,events};results.push(result);fs.writeFileSync(path.join(root,'results.json'),JSON.stringify(results,null,2));
  console.log(JSON.stringify({scenario:scene.name,decisions}));
  assert(decisions.some(d=>typeof d.probability==='number'),'must receive a real decision, not unavailable fallback');
  assert.equal(decisions.filter(d=>d.resumed).length,scene.expected?1:0,scene.name);
  if(scene.expected){assert(decisions.some(d=>d.reason==='resume_limit'),'hard limit after one continuation');assert(decisions.find(d=>d.resumed).continuation_request_key,'usage join key');assert(decisions.find(d=>d.resumed).probability>=0.9);assert.equal(decisions.find(d=>d.resumed).threshold,0.9);assert.equal(decisions.find(d=>d.resumed).structural_signal,true);}
 }
 const q=spawnSync('python',['-I','-c',"import sqlite3,json,sys; c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True);print(json.dumps(c.execute('select run_id,request_key,model_id,source,purpose from usage order by finalized_at_ms').fetchall()))",path.join(root,'data','database.sqlite')],{encoding:'utf8'});assert.equal(q.status,0,q.stderr);const usage=JSON.parse(q.stdout);assert(usage.length>=3);assert(usage.every(u=>u[2].includes('haiku')));console.log('USAGE='+JSON.stringify(usage));fs.writeFileSync(path.join(root,'usage.json'),JSON.stringify(usage,null,2));
 for(const result of results) for(const d of result.decisions.filter(d=>d.resumed)) {assert(usage.some(u=>u[0]===d.run_id&&u[1]===d.request_key));assert(usage.some(u=>u[0]===d.run_id&&u[1]===d.continuation_request_key));}
 console.log('PASS isolated 18822 EARLY-STOP Haiku acceptance');
} finally {
 rpc?.close();const stop=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{encoding:'utf8'});if(stop.status!==0&&child.exitCode===null)console.error(stop.stderr);fs.closeSync(log);
}
