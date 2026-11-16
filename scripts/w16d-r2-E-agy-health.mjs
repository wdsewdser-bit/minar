// Read-only CLI health and quota checks; no AGY conversation is sent.
import fs from 'node:fs';import path from 'node:path';import {spawn,spawnSync} from 'node:child_process';import assert from 'node:assert/strict';import {Rpc} from './live-rpc.mjs';
const root=fs.mkdtempSync('D:/harness-tmp/w16d-r2-E-agy-');const exe=path.join(root,'harness.exe');fs.copyFileSync('D:/harness-target/debug/harness.exe',exe);
const target={provider_id:'agy',model_id:'gemini-4-hydrogen-high',default_thinking:'high'};fs.writeFileSync(path.join(root,'config.json'),JSON.stringify({schema_version:19,providers:[{id:'agy',kind:'agy',base_url:'cli://agy',api_key_env:'',models:['gemini-4-hydrogen-high']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}]))}));
const out=fs.openSync(path.join(root,'server.log'),'w');const child=spawn(exe,['serve','--port','18807','--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{stdio:['ignore',out,out]});let rpc;const delay=ms=>new Promise(r=>setTimeout(r,ms));
try{
 const base='http://127.0.0.1:18807';for(let n=0;n<120;n++){try{if((await fetch(base+'/healthz')).ok)break;}catch{}await delay(250);}
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],18807);await rpc.connect();
 const before=await rpc.call('provider.check',{provider_id:'agy'});assert.equal(before.available,true);console.log(JSON.stringify({step:'before-quota',available:before.available,reason:before.reason}));
 let usage=await rpc.call('usage.get',{});for(let n=0;n<55&&usage.refreshing;n++){await delay(500);usage=await rpc.call('usage.get',{});}
 const after=await rpc.call('provider.check',{provider_id:'agy'});assert.equal(after.available,true);console.log(JSON.stringify({step:'after-quota',available:after.available,quota:usage.quota_buckets.map(q=>({id:q.quota_bucket_id,reason:q.unavailable_reason,windows:q.windows.length})),refreshing:usage.refreshing,root}));
 if(usage.quota_buckets[0].windows.length===0)assert.match(usage.quota_buckets[0].unavailable_reason,/额度查询超时|额度查询失败|额度查询登录失败/);
}finally{rpc?.close();spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{stdio:'ignore'});fs.closeSync(out);}
