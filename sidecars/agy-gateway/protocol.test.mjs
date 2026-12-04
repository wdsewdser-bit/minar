import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import { replaceRequest, cliModel, upstreamEvents, merge, bindAbort } from './protocol.mjs'

test('replace agy defaults and recursively strip only $schema from tools',()=>{
  const format={type:['string','null'],additionalProperties:false,properties:{x:{oneOf:[{const:'x',$schema:'draft'},{anyOf:[{format:'uri',$ref:'#/$defs/url'}]}]}},$defs:{url:{type:'string'}},default:null}
  const input={contents:[{role:'user',parts:[{functionResponse:{name:'f',response:{$schema:'user data'}}}]}],tools:[{functionDeclarations:[{name:'f',parametersJsonSchema:{$schema:'draft',...format}}]}], generationConfig:{thinkingConfig:{thinkingLevel:'LOW'}}}
  const out=replaceRequest({project:'p',request:{contents:[1],generationConfig:{maxOutputTokens:10},systemInstruction:{parts:[{}]}}},input)
  assert.equal(out.project,'p');assert.deepEqual(out.request.contents,input.contents)
  assert.deepEqual(out.request.generationConfig,input.generationConfig);assert.equal(out.request.systemInstruction,undefined)
  delete format.properties.x.oneOf[0].$schema
  assert.deepEqual(out.request.tools[0].functionDeclarations[0].parametersJsonSchema,format)
  assert.equal(input.tools[0].functionDeclarations[0].parametersJsonSchema.$schema,'draft')
  assert.equal(cliModel('gemini-4-hydrogen',input.generationConfig),'gemini-4-hydrogen-low')
})

test('preserve opaque signed parts and raw usage across SSE and JSON',async()=>{
  const call={functionCall:{name:'f',id:'new-id',args:{}},thoughtSignature:'opaque'}
  const a={candidates:[{index:0,content:{role:'model',parts:[call]}}]}
  const b={candidates:[{index:0,finishReason:'STOP',content:{parts:[{text:'ok'}]}}],usageMetadata:{promptTokenCount:200,cachedContentTokenCount:120,thoughtsTokenCount:8}}
  const wire=[a,b].map(response=>'data: '+JSON.stringify({response})+'\r\n\r\n').join('')
  const events=[];for await(const x of upstreamEvents(Readable.from([Buffer.from(wire.slice(0,77)),Buffer.from(wire.slice(77))])))events.push(x.response)
  assert.deepEqual(events,[a,b]);const out={};for(const e of events)merge(out,e)
  assert.deepEqual(out.usageMetadata,b.usageMetadata);assert.deepEqual(out.candidates[0].content.parts,[call,{text:'ok'}])
  assert.deepEqual(replaceRequest({}, {contents:[{role:'model',parts:[call]}]}).request.contents[0].parts,[call])
})

test('non-streaming merge reuses each output parts array and preserves order',()=>{
  const out={};const first={index:0,content:{role:'model',parts:[{text:'first'}]}};
  merge(out,{candidates:[first,{index:1,content:{parts:[{text:'other'}]}}]});
  const arrays=out.candidates.map(c=>c.content.parts);
  for(let i=0;i<8000;i++) merge(out,{candidates:[{index:i%2,content:{parts:[{text:String(i)}]}}]});
  merge(out,{candidates:[{index:0,finishReason:'STOP'}]});
  assert.equal(out.candidates[0].content.parts,arrays[0]);
  assert.equal(out.candidates[1].content.parts,arrays[1]);
  assert.equal(out.candidates[0].content.role,'model');
  assert.equal(out.candidates[0].finishReason,'STOP');
  for(let i=0;i<8000;i++) assert.equal(arrays[i%2][1+Math.floor(i/2)].text,String(i));
  assert.deepEqual(first.content.parts,[{text:'first'}]);
});

test('growing history preserves the signed prefix without reusing or accepting a client sessionId',()=>{
  const prefix=[{role:'user',parts:[{text:'fixed prefix'}]}]
  const first=replaceRequest({request:{sessionId:'123'}},{contents:prefix})
  const signed={role:'model',parts:[{text:'previous answer',thoughtSignature:'opaque'}]}
  const follow={role:'user',parts:[{text:'follow up'}]}
  const second=replaceRequest({request:{sessionId:'456',contents:[{role:'user',parts:[{text:'agy marker'}]}]}},{
    sessionId:'client supplied',contents:[...prefix,signed,follow],
  })
  assert.equal(first.request.sessionId,'123')
  assert.equal(second.request.sessionId,'456')
  assert.deepEqual(second.request.contents,[...first.request.contents,signed,follow])
})

test('missing signature is forwarded natively, never turned into text or invented',()=>{
  const contents=[{role:'model',parts:[{functionCall:{id:'unsigned',name:'f'}}]}]
  assert.deepEqual(replaceRequest({}, {contents}).request.contents,contents)
})

test('disconnect aborts upstream and kills only the corresponding child',()=>{
  const a=new EventEmitter(),b=new EventEmitter(),events=[]
  bindAbort(a,{child:101,abort:()=>events.push('abort A')},pid=>events.push(pid))
  bindAbort(b,{child:202,abort:()=>events.push('abort B')},pid=>events.push(pid))
  a.emit('close');a.emit('close');b.writableFinished=true;b.emit('close')
  assert.deepEqual(events,['abort A',101])
})
