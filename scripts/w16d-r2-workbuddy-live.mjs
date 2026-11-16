import fs from 'node:fs';import path from 'node:path';import {spawn,spawnSync} from 'node:child_process';import assert from 'node:assert/strict';import {Rpc} from './live-rpc.mjs';
const root=fs.mkdtempSync('D:/harness-tmp/w16d-r2-workbuddy-');const exe=path.join(root,'harness.exe');fs.copyFileSync('D:/harness-target/debug/harness.exe',exe);
const base='http://127.0.0.1:18803';const delay=ms=>new Promise(r=>setTimeout(r,ms));
const user=JSON.parse(fs.readFileSync(path.join(process.env.USERPROFILE,'.harness/config.json'),'utf8'));
const wb=user.providers.find(p=>p.id==='workbuddy');assert(wb);
for(const broken of [false,true]){
 const directory=path.join(root,broken?'offline':'online');fs.mkdirSync(directory);
 const config={schema_version:18,providers:[{...wb,base_url:broken?'http://127.0.0.1:19998/v1':wb.base_url}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:{provider_id:'workbuddy',model_id:'deepseek-v4.1-flash',default_thinking:'off'},fallback:null}]))};
 fs.writeFileSync(path.join(directory,'config.json'),JSON.stringify(config));const out=fs.openSync(path.join(directory,'server.log'),'w');
 const child=spawn(exe,['serve','--port','18803','--data-dir',path.join(directory,'data'),'--auth-dir',path.join(directory,'auth'),'--config',path.join(directory,'config.json'),'--no-open'],{stdio:['ignore',out,out]});let rpc;
 try{
  for(let n=0;n<120;n++){try{if((await fetch(base+'/healthz')).ok)break;}catch{}await delay(250);}
  const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],18803);await rpc.connect();
  const status=await rpc.call('provider.check',{provider_id:'workbuddy'});
  if(broken){assert.equal(status.available,false);assert.match(status.reason,/workbuddy 桥接未启动/);console.log(JSON.stringify({step:'offline',available:status.available,reason:status.reason}));continue;}
  assert.equal(status.available,true);const session=await rpc.mutate('session.create',{workspace_id:'isolated',title:'workbuddy low live',baseline_tier:'low',policy_id:'default'});
  await rpc.call('event.subscribe',{session_ids:[session.session_id],include_global:false,mode:'baseline'});
  await rpc.mutate('turn.send',{session_id:session.session_id,skip_prefetch:true,content:[{type:'text',text:'Reply with exactly: workbuddy-ok'}]});
  let timeline;
  for(let n=0;n<180;n++){timeline=await rpc.call('session.get',{session_id:session.session_id,include:'timeline'});if(timeline.messages?.some(m=>m.role==='assistant'))break;await delay(500);}
  const assistant=timeline.messages.find(m=>m.role==='assistant');assert(assistant?.text?.includes('workbuddy-ok'));
  console.log(JSON.stringify({step:'low-turn',provider:timeline.backend_id??'workbuddy',model:timeline.model_id,reply:assistant.text,root:directory}));
 }finally{rpc?.close();const result=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{stdio:'ignore'});if(result.status!==0&&child.exitCode===null)throw Error('cleanup failed');fs.closeSync(out);await delay(500);}
}
