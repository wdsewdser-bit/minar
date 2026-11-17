// Isolated 18821 only. Main and every child are Haiku. No production config/database reads.
import fs from 'node:fs';import os from 'node:os';import path from 'node:path';import net from 'node:net';import assert from 'node:assert/strict';import {spawn,spawnSync} from 'node:child_process';import {Rpc} from './live-rpc.mjs';
const port=18821,base='http://127.0.0.1:'+port;
await new Promise((resolve,reject)=>{const s=net.createServer();s.once('error',reject);s.listen(port,'127.0.0.1',()=>s.close(resolve));});
const resume=process.env.HARNESS_PREFETCH_RESUME_ROOT;assert(!resume||resume.includes('harness-pfnext-'),'resume only isolated test roots');
const root=resume??fs.mkdtempSync(path.join(os.tmpdir(),'harness-pfnext-')),exe=path.join(root,'harness.exe');
fs.copyFileSync(process.env.HARNESS_PREFETCH_EXE??'D:/harness-target/debug/harness.exe',exe);
const price={input:1,output:5,cache_read:.1,cache_write_5m:1.25,cache_write_1h:2};
const target={provider_id:'claude-bridge',model_id:'claude-haiku-5-5',default_thinking:'off'};
const config={schema_version:20,providers:[{id:'claude-bridge',kind:'claude-bridge',base_url:'cli://claude',api_key_env:'',models:['claude-haiku-5-5']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}])),decision_api:{prefetch_backend:'gemini',prefetch_mode:'agent',prefetch_next:true,prefetch_cost_gate:true,timeout_ms:3000,prefetch_subagent_timeout_ms:30000,prefetch_prices:{'claude-bridge/claude-haiku-5-5':price}}};
fs.writeFileSync(path.join(root,'config.json'),JSON.stringify(config));fs.writeFileSync(path.join(root,'prices.json'),JSON.stringify(config.decision_api.prefetch_prices));
const workspace=path.join(root,'data','workspaces','isolated');fs.mkdirSync(path.join(workspace,'src'),{recursive:true});
const worker=Array.from({length:260},(_,i)=>'# helper_'+(i+1));worker[249]='def dispatch(job, total):';worker[250]='    limit = job.get("limit", 10)';worker[251]='    raise RuntimeError(f"quota exceeded: total={total} limit={limit}")';worker[253]='def run(job):';worker[254]='    total = sum(job["items"])';worker[255]='    return dispatch(job, total)';fs.writeFileSync(path.join(workspace,'src','worker.py'),worker.join('\n').replaceAll('\\n','\n')+'\n');
const scheduler=Array.from({length:600},(_,i)=>'// helper_'+(i+1));scheduler[479]='pub fn dispatch_exact() { panic!("missing guard"); }';fs.writeFileSync(path.join(workspace,'src','scheduler.rs'),scheduler.join('\n')+'\n');
fs.writeFileSync(path.join(workspace,'src','entry.py'),'from router import route\ndef run():\n    return route("urgent")\n');fs.writeFileSync(path.join(workspace,'src','router.py'),'from policy import mapping\ndef route(key):\n    return mapping[key]\n');fs.writeFileSync(path.join(workspace,'src','policy.py'),'mapping = {"urgent": "slow"}\n');
const git=spawnSync('git',['init','-q'],{cwd:workspace,encoding:'utf8'});assert.equal(git.status,0,git.stderr);const add=spawnSync('git',['add','.'],{cwd:workspace,encoding:'utf8'});assert.equal(add.status,0,add.stderr);
const log=fs.openSync(path.join(root,'server.log'),'w');const child=spawn(exe,['serve','--port',String(port),'--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{stdio:['ignore',log,log]});
const delay=ms=>new Promise(r=>setTimeout(r,ms));let rpc;const results=resume&&fs.existsSync(path.join(root,'scenarios.json'))?JSON.parse(fs.readFileSync(path.join(root,'scenarios.json'),'utf8')):[];console.log('TEMP_ROOT='+root);
const scenarios=[
 {name:'traceback',text:'为什么崩溃了？只解释根因，不修改文件。\nTraceback (most recent call last):\n  File "src/worker.py", line 256, in run\n    return dispatch(job, total)\n  File "src/worker.py", line 252, in dispatch\n    raise RuntimeError(...)\nRuntimeError: quota exceeded: total=12 limit=2',expect:'local'},
 {name:'long_file',text:'解释 src/scheduler.rs:480 的实现为何会崩溃，不要修改代码。只需该行附近的窗口，不追踪其他模块。',expect:'local'},
 {name:'multi_hop',text:'请跨 src/entry.py、src/router.py 和 src/policy.py 追踪调用链与配置：为什么 urgent 最终进入 slow？必须核实三个模块，不能只看一个窗口。不要修改。',expect:'cost_block'},
 {name:'no_code',text:'不用看任何文件，也不要用工具，请用一句话回答：你好。',expect:'pass'},
 {name:'timeout',text:'请跨 src/entry.py、src/router.py 和 src/policy.py 调查 urgent 路由到 slow 的根因，必须追踪多个模块。不要修改。',expect:'timeout',gate:false,timeout:100},
 // Explicit diagnostic overrides, not same-price savings claims.
 {name:'multi_hop_gate_off_probe',text:'请跨 src/entry.py、src/router.py 和 src/policy.py 调查 urgent 路由到 slow 的根因，必须追踪多个模块。不要修改。',expect:'agent',gate:false},
 {name:'skip_probe',text:'请跨 src/entry.py、src/router.py 和 src/policy.py 调查 urgent 路由到 slow 的根因，必须追踪多个模块。不要修改。',expect:'skip',gate:false},
 {name:'long_file_control',text:'解释 src/scheduler.rs:480 的实现为何会崩溃，不要修改代码。只需该行附近的窗口，不追踪其他模块。',expect:'control',skip:true}
];
try{
 for(let i=0;i<240;i++){if(child.exitCode!==null)throw Error('server exited '+child.exitCode);try{if((await fetch(base+'/healthz')).ok)break;}catch{}if(i===239)throw Error('health deadline');await delay(250);}
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],port);await rpc.connect();assert((await rpc.call('provider.check',{provider_id:'claude-bridge'})).available);
 let lastSettings='';
 const settings=await rpc.call('decision.get');assert(settings.configured,'Gemini key must be available through the optional environment setting; not copied from production');
 if(resume){for(let i=scenarios.length-1;i>=0;i--){const scene=scenarios[i];if(results.some(r=>r.scenario===scene.name&&(scene.skip||r.decision&&!r.decision.fallback))){scenarios.splice(i,1);}else{scene.attempt=1+Math.max(0,...results.filter(r=>r.scenario===scene.name).map(r=>r.attempt??1));}}}
 for(const scene of scenarios){
  const patch={prefetch_next:true,prefetch_cost_gate:scene.gate??true,prefetch_subagent_timeout_ms:scene.timeout??30000};const encoded=JSON.stringify(patch);if(encoded!==lastSettings){await rpc.call('decision.set',{config:patch});lastSettings=encoded;}
  const created=await rpc.mutate('session.create',{workspace_id:'isolated',baseline_tier:'low',title:'PREFETCH-NEXT '+scene.name,explicit_model:'claude-bridge/claude-haiku-5-5',thinking:'off',policy_id:'default'});const sid=created.session_id;let view=await rpc.call('session.get',{session_id:sid});await rpc.mutate('session.update',{session_id:sid,expected_seq:view.view_revision,patch:{features_patch:{enable_prefetch:true,enable_anti_slump:false,enable_rationale:false}}});await rpc.call('event.subscribe',{session_ids:[sid],include_global:false,mode:'baseline'});
  const before=rpc.notes.length;await rpc.mutate('turn.send',{session_id:sid,skip_prefetch:scene.skip??false,content:[{type:'text',text:scene.text}]});let done,skipped=false;const rejected=new Set();
  for(let i=0;i<360;i++){
   // Baseline event notifications use stream_id on some protocol versions.
   const all=rpc.notes.slice(before).filter(n=>n.method==='event').map(n=>n.params);
   for(const e of all){if(e.type==='permission.requested'&&!rejected.has(e.data.permission_id)){rejected.add(e.data.permission_id);await rpc.mutate('permission.reply',{permission_id:e.data.permission_id,decision:'reject'});}}
   if(scene.expect==='skip'&&!skipped){const p=all.find(e=>e.type==='prefetch.progress'&&e.data.skippable);if(p){await rpc.mutate('prefetch.skip',{session_id:sid,call_id:p.data.call_id});skipped=true;}}
   done=all.find(e=>e.type==='run.finished');if(done)break;await delay(500);
  }
  assert(done,scene.name+': main turn must finish');assert.equal(done.data.status,'succeeded',scene.name);
  const ev=rpc.notes.slice(before).filter(n=>n.method==='event').map(n=>n.params);const decisions=ev.filter(e=>e.type==='decision.completed'&&e.data.phase==='completed');const started=ev.filter(e=>e.type==='subagent.started');const timing=ev.find(e=>e.type==='prefetch.timing');const progress=ev.filter(e=>e.type==='prefetch.progress');const terminal=ev.find(e=>e.type==='subagent.completed'||e.type==='subagent.failed');
  const mainStart=ev.findIndex(e=>e.type==='run.started');const mainTools=ev.slice(mainStart<0?ev.length:mainStart).filter(e=>e.type==='tool.state'&&e.data.state==='running').map(e=>e.data.name);
  const result={main_tools:mainTools,scenario:scene.name,attempt:scene.attempt??1,session_id:sid,expect:scene.expect,cost_estimate:ev.find(e=>e.type==='prefetch.cost_estimate')?.data??null,cost_gate:scene.gate??true,decision:decisions.at(-1)?.data??null,dispatched:started.length,subagent:terminal?.data??null,timing:timing?.data??null,progress:progress.map(e=>e.data),skipped,main_status:done.data.status};results.push(result);if(result.decision?.fallback && !scene.skip && result.attempt<6){scenarios.push({...scene,attempt:result.attempt+1});}fs.writeFileSync(path.join(root,'scenarios.json'),JSON.stringify(results,null,2));console.log(JSON.stringify({scenario:scene.name,decision:result.decision?.result,dispatched:result.dispatched,timed_out:result.subagent?.timed_out,skipped,total_ms:result.timing?.total_ms}));
 }
 const stats=spawnSync('python',['-I','scripts/prefetch-cost-stats.py',path.join(root,'data','database.sqlite'),'--prices',path.join(root,'prices.json'),'--output',path.join(root,'costs.json')],{encoding:'utf8'});assert.equal(stats.status,0,stats.stderr);const costs=JSON.parse(fs.readFileSync(path.join(root,'costs.json'),'utf8'));
 for(const r of results){const round=costs.rounds.find(t=>t.session_id===r.session_id);assert(round,'round accounting');r.usage=round.usage;r.cost_usd=round.cost_usd;r.known_cost_usd=round.known_cost_usd;r.tokens=round.tokens;assert(r.usage.some(u=>u.purpose==='main'));assert(r.usage.every(u=>u.model_id.includes('haiku')));console.log(JSON.stringify({scenario:r.scenario,cost_usd:r.cost_usd,tokens:r.tokens,usage:r.usage.map(({request_key,purpose,source,model_id,input_uncached,output_total,cache_read,cache_write_total,cache_write_5m,cache_write_1h,cost_usd})=>({request_key,purpose,source,model_id,input_uncached,output_total,cache_read,cache_write_total,cache_write_5m,cache_write_1h,cost_usd}))}));}
 fs.writeFileSync(path.join(root,'report.json'),JSON.stringify({root,prices:config.decision_api.prefetch_prices,results,costs},null,2));
 for(const name of new Set(scenarios.filter(s=>!s.skip).map(s=>s.name))){assert(results.some(r=>r.scenario===name&&r.decision&&!r.decision.fallback),name+': API unavailable on all trials (raw fallback rounds retained)');}
 for(const r of results){if(r.decision?.fallback)continue;if(!['timeout','skip'].includes(r.expect))assert(r.cost_usd!==null,r.scenario+': fully priced usage');if(r.expect==='local'){assert.equal(r.dispatched,0);assert(r.progress.some(p=>p.phase==='local')&&r.timing?.action==='prefetch',r.scenario+': exact local evidence');}if(['cost_block','pass','control'].includes(r.expect))assert.equal(r.dispatched,0);if(r.expect==='cost_block')assert.equal(r.cost_estimate?.estimate.reason,'main_not_dearer');if(r.expect==='pass')assert(r.decision.result.answers.prefetch<0.5);if(r.expect==='timeout')assert.equal(r.subagent?.timed_out,true);if(r.expect==='agent')assert.equal(r.dispatched,1);if(r.expect==='skip'){assert(r.skipped);assert(r.progress.some(p=>p.state==='skipped'));}}
 console.log('PASS PREFETCH-NEXT isolated Haiku acceptance');
}finally{rpc?.close();const stop=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{encoding:'utf8'});if(stop.status!==0&&child.exitCode===null)console.error(stop.stderr);fs.closeSync(log);}
