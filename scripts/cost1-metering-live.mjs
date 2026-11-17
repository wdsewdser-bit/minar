// Isolated real Haiku acceptance: never uses the production port or data/auth directory.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import net from 'node:net';
import assert from 'node:assert/strict';
import {spawn,spawnSync} from 'node:child_process';
import {Rpc} from './live-rpc.mjs';
const port=18820, base='http://127.0.0.1:'+port;
await new Promise((resolve,reject)=>{const s=net.createServer();s.once('error',reject);s.listen(port,'127.0.0.1',()=>s.close(resolve));});
const root=fs.mkdtempSync(path.join(os.tmpdir(),'harness-cost1-'));
const exe=path.join(root,'harness.exe');
fs.copyFileSync('D:/harness-target/debug/harness.exe',exe);
const target={provider_id:'claude-bridge',model_id:'claude-haiku-5-5',default_thinking:'low'};
fs.writeFileSync(path.join(root,'config.json'),JSON.stringify({schema_version:20,providers:[{id:'claude-bridge',kind:'claude-bridge',base_url:'cli://claude',api_key_env:'',models:['claude-haiku-5-5']}],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}]))}));
const log=fs.openSync(path.join(root,'server.log'),'w');
const child=spawn(exe,['serve','--port',String(port),'--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--no-open'],{stdio:['ignore',log,log]});
const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));let rpc;
console.log('TEMP_ROOT='+root);
try {
 let healthy=false;
 for(let i=0;i<240;i++){if(child.exitCode!==null)throw Error('server exited '+child.exitCode);try{if((await fetch(base+'/healthz')).ok){healthy=true;break;}}catch{}await delay(250);}
 assert(healthy,'isolated server healthy');
 const login=await fetch(base+'/auth/local/browser',{method:'POST',headers:{Origin:base}});assert.equal(login.status,200);
 rpc=new Rpc(login.headers.get('set-cookie').split(';')[0],port);await rpc.connect();
 const status=await rpc.call('provider.check',{provider_id:'claude-bridge'});assert(status.available,'Claude bridge available');
 const session=await rpc.mutate('session.create',{workspace_id:'isolated',baseline_tier:'low',policy_id:'default'});
 await rpc.call('event.subscribe',{session_ids:[session.session_id],include_global:false,mode:'baseline'});
 await rpc.mutate('turn.send',{session_id:session.session_id,skip_prefetch:true,content:[{type:'text',text:'Reply with exactly: COST-1a Haiku metering verified. Do not use tools.'}]});
 let finished;
 for(let i=0;i<240;i++){finished=rpc.notes.find(n=>n.method==='event'&&n.params?.type==='run.finished');if(finished)break;await delay(500);}
 assert(finished,'real turn completed');assert.equal(finished.params.data.status,'succeeded');
 const py=String.raw`import sqlite3,sys,json
from pathlib import Path
c=sqlite3.connect(Path(sys.argv[1]).as_uri()+'?mode=ro',uri=True)
c.row_factory=sqlite3.Row
c.execute('PRAGMA query_only=ON')
queries=["SELECT id,tier,backend_id,model_id,state,started_at_ms,ended_at_ms FROM run ORDER BY started_at_ms", "SELECT request_key,purpose,source,provider_id,model_id,input_uncached,output_total,cache_read,cache_write_total,cache_write_5m,cache_write_1h FROM usage ORDER BY finalized_at_ms"]
for q in queries:
 print(q+';')
 rows=[dict(r) for r in c.execute(q)]
 print(json.dumps(rows,ensure_ascii=False))
 assert rows
 if 'FROM usage' in q:
  assert all(r['source']=='reported' and r['purpose']=='main' and 'haiku' in r['model_id'] and r['output_total']>0 for r in rows)
 else:
  assert all(r['state']=='succeeded' and 'haiku' in r['model_id'] for r in rows)
`;
 const query=spawnSync('python',['-I','-c',py,path.join(root,'data','database.sqlite')],{encoding:'utf8'});
 console.log(query.stdout);if(query.stderr)console.error(query.stderr);assert.equal(query.status,0,'read-only SQL acceptance');
 fs.writeFileSync(path.join(root,'acceptance.txt'),query.stdout);
 console.log('PASS real Haiku usage/run SQL acceptance');
} finally {
 rpc?.close();
 const stopped=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{encoding:'utf8'});
 if(stopped.status!==0&&child.exitCode===null)console.error('isolated server cleanup failed: '+stopped.stderr);
 fs.closeSync(log);
}
