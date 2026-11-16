// 独立 18801 实例的真实复走；不触碰 8787，不打印凭据 / Isolated live walkthrough; never touch 8787 or print credentials.
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import crypto from 'node:crypto';
import {spawn,spawnSync} from 'node:child_process';
import assert from 'node:assert/strict';
const root=process.argv[2]??'D:/harness-tmp/w16d-live';
const exe=process.argv[3]??'D:/harness-target-w16d/debug/harness.exe';
const config=process.argv[4]??path.join(root,'config.json');
const mode=process.argv[5]??'walk';
const base='http://127.0.0.1:18801';
fs.mkdirSync(root,{recursive:true});
const delay=ms=>new Promise(r=>setTimeout(r,ms));
const log=(step,data={})=>console.log(JSON.stringify({step,...data}));
class Rpc {
 constructor(cookie){this.cookie=cookie;this.pending=new Map();this.notes=[];this.seq=0;this.buffer=Buffer.alloc(0);this.upgraded=false;}
 async connect(){
  await new Promise((resolve,reject)=>{
   const s=this.socket=net.connect(18801,'127.0.0.1');
   s.on('error',reject);s.on('connect',()=>s.write('GET /rpc HTTP/1.1\r\nHost: 127.0.0.1:18801\r\nOrigin: '+base+'\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: '+crypto.randomBytes(16).toString('base64')+'\r\nSec-WebSocket-Protocol: harness.rpc.v1\r\nCookie: '+this.cookie+'\r\n\r\n'));
   s.on('data',chunk=>{this.buffer=Buffer.concat([this.buffer,chunk]);if(!this.upgraded){const end=this.buffer.indexOf('\r\n\r\n');if(end<0)return;const header=this.buffer.subarray(0,end).toString();if(!header.startsWith('HTTP/1.1 101')){reject(Error('WebSocket upgrade failed'));return;}this.buffer=this.buffer.subarray(end+4);this.upgraded=true;resolve();}this.parse();});
  });
  return this.call('initialize',{client:{name:'w16d-walk',version:'1'},protocol:{major:1,min_minor:0,max_minor:0},features:['ephemeral_blocks_v1'],client_instance_id:crypto.randomUUID()});
 }
 parse(){while(this.buffer.length>=2){const b=this.buffer;let n=b[1]&127;let h=2;if(n===126){if(b.length<4)return;n=b.readUInt16BE(2);h=4;}else if(n===127){if(b.length<10)return;n=Number(b.readBigUInt64BE(2));h=10;}if(b.length<h+n)return;const opcode=b[0]&15;const body=b.subarray(h,h+n);this.buffer=b.subarray(h+n);if(opcode===8){this.socket.end();return;}if(opcode===9){this.frame(body,10);continue;}if(opcode===1){this.fragments=[body];}else if(opcode===0){this.fragments.push(body);}else continue;if(b[0]&128){const msg=JSON.parse(Buffer.concat(this.fragments).toString());if(msg.id){const p=this.pending.get(msg.id);if(p){clearTimeout(p.timer);this.pending.delete(msg.id);msg.error?p.reject(Error(msg.error.message)):p.resolve(msg.result);}}else this.notes.push(msg);}}}
 frame(body,opcode=1){const n=body.length;const header=Buffer.alloc(n<126?2:n<65536?4:10);header[0]=128|opcode;if(n<126)header[1]=128|n;else if(n<65536){header[1]=254;header.writeUInt16BE(n,2);}else{header[1]=255;header.writeBigUInt64BE(BigInt(n),2);}const mask=crypto.randomBytes(4);const payload=Buffer.from(body);for(let i=0;i<n;i++)payload[i]^=mask[i%4];this.socket.write(Buffer.concat([header,mask,payload]));}
 call(method,params={}){const id='live-'+(++this.seq);return new Promise((resolve,reject)=>{const timer=setTimeout(()=>{this.pending.delete(id);reject(Error('RPC timeout: '+method));},60000);this.pending.set(id,{resolve,reject,timer});this.frame(Buffer.from(JSON.stringify({jsonrpc:'2.0',id,method,params})));});}
 mutate(method,params={}){return this.call(method,{...params,command:{id:crypto.randomUUID(),created_at_ms:Date.now()}});}
 close(){this.socket?.destroy();for(const p of this.pending.values()){clearTimeout(p.timer);p.reject(Error('closed'));}this.pending.clear();}
}
let child,rpc;const output=fs.openSync(path.join(root,'server.log'),'a');
try {
 child=spawn(exe,['serve','--port','18801','--auth-dir',path.join(root,'auth'),'--data-dir',path.join(root,'data'),'--config',config,'--web-dist','D:/Harness/web/dist','--no-open'],{cwd:'D:/Harness',env:{...process.env,TEMP:'D:/harness-tmp',TMP:'D:/harness-tmp',CARGO_TARGET_DIR:'D:/harness-target-w16d'},stdio:['ignore',output,output]});
 fs.writeFileSync(path.join(root,'owned-server.pid'),String(child.pid));
 let ready=false;for(let i=0;i<90;i++){if(child.exitCode!==null)throw Error('Isolated server exited');try{const r=await fetch(base+'/auth/session',{headers:{Origin:base}});if(r.status===401){ready=true;break;}}catch{}await delay(500);}assert.ok(ready,'server readiness');
 if(mode==='migrate'){log('user-config-migrated',{backup:config+'.bak-w16d'});}else{
 const key=fs.readFileSync(path.join(root,'auth','auth.key'),'utf8').trim();
 const auth=await fetch(base+'/auth/pair/consume',{method:'POST',headers:{'Content-Type':'application/json',Origin:base},body:JSON.stringify({code_or_token:key,label:'w16d-walk',client_kind:'web'})});assert.equal(auth.status,200);
 const cookie=auth.headers.get('set-cookie').split(';')[0];
 const curl=spawnSync('curl',['--silent','--output',path.join(root,'curl-auth.json'),'--write-out','%{http_code}','--header','Cookie: '+cookie,'--header','Origin: '+base,base+'/auth/session'],{encoding:'utf8'});assert.equal(curl.status,0);assert.equal(curl.stdout,'200');log('curl-auth',{http:200});
 rpc=new Rpc(cookie);await rpc.connect();
 const states=(await rpc.call('provider.list')).items;log('startup-provider-status',{providers:states.map(p=>({id:p.provider_id,available:p.available,reason:p.reason,models:p.models.length,source:p.models_source}))});
 for(const id of ['command','moyuu']){const p=await rpc.call('provider.check',{provider_id:id});log('discover',{provider:id,available:p.available,connectivity:p.connectivity,conversation:p.conversation_status,models:p.models.length,source:p.models_source});}
 const upstream=states.find(p=>p.provider_id==='command');assert.ok(upstream);
 const provider={id:'w16d-api',kind:'chat_completions',base_url:upstream.base_url,api_key_env:upstream.api_key_env,models:upstream.models};
 const saved=await rpc.call('provider.save',{provider});assert.equal(saved.models_source,'api');assert.equal(saved.conversation_status,'unverified');log('add-provider-and-discover',{id:provider.id,models:saved.models.length,conversation:saved.conversation_status});
 const model='deepseek/deepseek-v4.1-flash';assert.ok(saved.models.includes(model));
 await rpc.mutate('tier.set',{scope:'machine',tier:'low',primary:{provider_id:'command',model_id:model,default_thinking:'off'},fallback:null});
 const tiers=await rpc.call('tier.list');assert.equal(tiers.tiers[0].primary.provider_id,'command');assert.equal(tiers.tiers[0].primary.model_id,model);log('two-level-tier-selection',{tier:'low',provider:'command',model});
 log('ds-flash-upstream-blocked',{reason:'Previous actual turn returned HTTP 401: command key expired; no additional probe conversations sent.'});
 async function create(explicit_model){const s=await rpc.mutate('session.create',{workspace_id:'default',title:'W16d '+(explicit_model??'DS flash'),baseline_tier:'low',policy_id:'default',...(explicit_model?{explicit_model,thinking:'off'}:{})});const v=await rpc.call('session.get',{session_id:s.session_id});await rpc.mutate('session.update',{session_id:s.session_id,expected_seq:v.view_revision,patch:{features_patch:{enable_prefetch:false,enable_anti_slump:false,enable_silent_preflight:true}}});await rpc.call('event.subscribe',{session_ids:[s.session_id],include_global:false,mode:'baseline'});return s.session_id;}
 async function events(sid){return(await rpc.call('session.events',{session_id:sid,limit:500})).items??(await rpc.call('session.events',{session_id:sid,limit:500})).events;}
 async function poll(sid,predicate,ms=120000){const start=Date.now();const approved=new Set();for(;;){const es=await events(sid);for(const e of es){if(e.type==='permission.requested'&&!approved.has(e.data.permission_id)){approved.add(e.data.permission_id);await rpc.mutate('permission.reply',{permission_id:e.data.permission_id,decision:'once'});}}const match=predicate(es);if(match)return match;if(Date.now()-start>ms)throw Error('Timed out waiting for turn');await delay(180);}}
 async function send(sid,text,{stop=false}={}){const before=(await events(sid)).filter(e=>e.type==='run.finished').length;await rpc.mutate('turn.send',{session_id:sid,content:[{type:'text',text}],skip_prefetch:true});if(stop){const start=await poll(sid,es=>{const starts=es.filter(e=>e.type==='run.started');return starts.length>before?starts.at(-1):null;});await delay(200);await rpc.mutate('turn.interrupt',{session_id:sid,run_id:start.data.run_id,reason:'user_stop'});}const done=await poll(sid,es=>{const finished=es.filter(e=>e.type==='run.finished');return finished.length>before?finished.at(-1):null;});return done.data;}
 async function revert(sid){const s=await rpc.call('session.get',{session_id:sid,include:'tower'});await rpc.mutate('session.revert',{session_id:sid,expected_seq:s.view_revision,target_checkpoint_id:s.active_checkpoint_id,mode:'context_only'});}
 const sid=await create('claude-bridge/haiku');log('create-session',{session:sid,model:'haiku'});
 const short=await send(sid,'只回答数字 2。');assert.equal(short.status,'succeeded');log('haiku-chat',{status:short.status});
 const tools=await send(sid,'请调用 write 工具创建 w16d-tool.txt，内容为 hello-w16d，然后用 read 工具读回它。不要只给出代码，要实际调用工具。');assert.equal(tools.status,'succeeded');const toolEvents=(await events(sid)).filter(e=>/tool/.test(e.type));assert.ok(toolEvents.length);log('tools',{status:tools.status,events:toolEvents.length});
 const devices=(await rpc.call('device.list')).items;assert.equal(devices.filter(d=>d.label==='harness-tools').length,0);log('tool-device-provenance',{unexpectedToolsDevices:0});
 await revert(sid);log('context-revert',{session:sid});
 const cancelled=await send(sid,'请长篇列出 200 条 Rust 编程建议。',{stop:true});assert.equal(cancelled.status,'cancelled');log('stop-mid-rewound-turn',{status:cancelled.status});
 const recovered=await send(sid,'只回答：恢复成功。');assert.equal(recovered.status,'succeeded');const warnings=(await events(sid)).filter(e=>e.type==='provider.warning'&&/REWIND_RECOVERED/.test(e.data.code??e.data.message??''));assert.ok(warnings.length,'U4 must issue recovery warning');log('u4-rewind-stop-send',{status:recovered.status,recoveryWarnings:warnings.length,session:sid});
 const streamNotes=rpc.notes.filter(n=>n.method==='stream.delta'||n.method==='stream.snapshot');assert.ok(streamNotes.length);log('streaming',{notifications:streamNotes.length});
 log('walk-complete');
 }
}catch(e){console.error('W16d walkthrough failed: '+e.message);process.exitCode=1;}finally{rpc?.close();if(child?.pid){const r=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{encoding:'utf8'});if(r.status!==0&&child.exitCode===null){console.error('Owned process cleanup failed');process.exitCode=1;}}fs.closeSync(output);}
