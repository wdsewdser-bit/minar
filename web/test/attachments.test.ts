import {test} from 'node:test';
import assert from 'node:assert/strict';
import {fileError,visionNotice,attachmentUrl} from '../src/attachmentsCore.ts';
import {sendComposerDraft} from '../src/rpcCore.ts';
test('image-only send references uploaded IDs, never base64',async()=>{
 let called:any;let cleared=false;
 const client={mutate:async(method:string,params:any)=>{called={method,params};}} as any;
 assert.equal(await sendComposerDraft(client,{session_id:'s',expected_seq:'0',text:' ',delivery:'queue',attachments:['att_a']},()=>{cleared=true;}),true);
 assert.equal(called.method,'turn.send');assert.deepEqual(called.params.content,[]);assert.deepEqual(called.params.attachments,['att_a']);assert.equal(cleared,true);
});
test('unsupported vision blocks before send; AGY explicitly warns skipped',()=>{
 assert.match(visionNotice('deepseek','deepseek-flash',false)!,/不支持看图/);
 assert.match(visionNotice('agy','gemini',true)!,/图片未送达/);
 assert.equal(visionNotice('claude-bridge','claude-haiku-5-5',true),undefined);
});
test('limits and unsupported image formats are actionable',()=>{
 assert.match(fileError({size:6*1024*1024,type:'image/png',name:'a.png'})!,/5 MiB/);
 assert.match(fileError({size:1,type:'image/svg+xml',name:'a.svg'})!,/仅支持/);
 assert.match(fileError({size:21*1024*1024,type:'application/pdf',name:'a.pdf'})!,/20 MiB/);
 assert.equal(fileError({size:1,type:'text/plain',name:'a.txt'}),undefined);
 assert.equal(attachmentUrl({id:'att_a',session_id:'s',name:'x',blob:{blake3:'',bytes:1,media_type:'text/plain'}}),'/api/sessions/s/attachments/att_a');
});
test('failed send preserves attachments and text for retry',async()=>{
 let cleared=false;const client={mutate:async()=>{throw Error('offline');}}as any;
 await assert.rejects(sendComposerDraft(client,{session_id:'s',expected_seq:'0',text:'test',delivery:'queue',attachments:['att_a']},()=>{cleared=true;}));assert.equal(cleared,false);
});
