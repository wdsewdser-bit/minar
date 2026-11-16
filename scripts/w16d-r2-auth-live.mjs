// Independent-port auth boundary evidence. No master key or cookie token is printed.
import {spawn,spawnSync} from 'node:child_process';
import {mkdtemp,writeFile,copyFile} from 'node:fs/promises';
import path from 'node:path';
const root=await mkdtemp('D:/harness-tmp/w16d-r2-auth-');
const exe=path.join(root,'harness.exe');await copyFile('D:/harness-target/debug/harness.exe',exe);
const target={provider_id:'isolated',model_id:'unused',default_thinking:'off'};
await writeFile(path.join(root,'config.json'),JSON.stringify({schema_version:17,providers:[],tiers:Object.fromEntries(['low','med','high','xhigh'].map(t=>[t,{primary:target,fallback:null}]))}));
const child=spawn(exe,['serve','--port','18804','--data-dir',path.join(root,'data'),'--auth-dir',path.join(root,'auth'),'--config',path.join(root,'config.json'),'--lan-address','10.0.0.2','--no-open'],{stdio:['ignore','ignore','pipe']});
let stderr='';child.stderr.on('data',b=>{stderr+=b;});
try {
 for(let i=0;i<120;i++){if(stderr.includes('listening'))break;if(child.exitCode!==null)throw Error('isolated server failed');await new Promise(r=>setTimeout(r,500));}
 const cases=[['LAN','http://10.0.0.2:18804','http://10.0.0.2:18804',false],['wrong-port','http://127.0.0.1:18804','http://127.0.0.1:18803',false],['no-origin','http://127.0.0.1:18804',null,false],['local','http://127.0.0.1:18804','http://127.0.0.1:18804',true]];
 for(const [name,base,origin,expected] of cases){
  const args=['--noproxy','*','--silent','--show-error','--max-time','15','-i','-X','POST',base+'/auth/local/browser'];if(origin)args.push('-H','Origin: '+origin);
  const output=spawnSync('curl.exe',args,{encoding:'utf8'});if(output.status!==0)throw Error('curl failed '+name);
  const cookie=/^set-cookie:/im.test(output.stdout);const status=output.stdout.match(/HTTP\/\S+ (\d+)/)?.[1];
  console.log(JSON.stringify({name,status,cookie}));if(cookie!==expected)throw Error('unexpected cookie '+name);
 }
 console.log(JSON.stringify({root,port:18804,original8787Touched:false}));
} finally {
 const killed=spawnSync('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{stdio:'ignore'});
 if(killed.status!==0&&child.exitCode===null)throw Error('failed to clean isolated service');
}
