// Control-plane discovery only: no prompt is submitted and no conversation is billed.
import {query} from '@anthropic-ai/claude-agent-sdk';
import {fileURLToPath} from 'node:url';
export async function supportedModels() {
 let release;const gate=new Promise(r=>{release=r;});
 const input=(async function*(){await gate;})();
 const abortController=new AbortController();
 const session=query({prompt:input,options:{cwd:process.cwd(),tools:[],settingSources:[],strictMcpConfig:true,abortController}});
 const timer=setTimeout(()=>abortController.abort(),12000);
 try{return await session.supportedModels();}finally{clearTimeout(timer);release();session.close();}
}
if(process.argv[1]===fileURLToPath(import.meta.url)){
 try{console.log(JSON.stringify(await supportedModels()));}catch{console.error('Claude model discovery unavailable');process.exitCode=1;}
}
