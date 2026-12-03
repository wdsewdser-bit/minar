import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createMcpHandler } from '../../mcp/harness-tools.mjs';
import { openCacheCatalog } from '../cache-baseline.mjs';
import { ClaudeBridgeSession } from '../session.mjs';
const check=async()=>({sdk:{available:true,version:'0.3.325',resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',can_tail_strip_thinking:false,warnings:[]});
const sid='11111111-1111-4111-8111-111111111111';
function messages() {return [{type:'system',subtype:'init',session_id:sid},{type:'assistant',uuid:'a1',session_id:sid,message:{role:'assistant',content:[{type:'text',text:'OK'}],usage:{input_tokens:1,cache_read_input_tokens:2048,cache_creation_input_tokens:0,output_tokens:1}}},{type:'result',subtype:'success',session_id:sid,is_error:false,result:'OK',usage:{input_tokens:1,cache_read_input_tokens:2048,cache_creation_input_tokens:0,output_tokens:1},total_cost_usd:0.0002}];}
test('ephemeral fork reuses real options, preserves identity and emits no session messages',async()=>{
 const calls=[],events=[];
 const s=new ClaudeBridgeSession({selfCheckFn:check,emitEvent:e=>events.push(e),sdkQuery:args=>{calls.push(args);return (async function*(){yield* messages();})();}});
 const harness = catalog => {
   const base = { command: 'node', args: ['harness-tools.mjs'], alwaysLoad: true,
     env: { HARNESS_MCP_ENDPOINT: 'http://127.0.0.1:1/mcp/tool', HARNESS_MCP_TOKEN: 'test' } };
   return { harness: base, ...(catalog && { fake: { ...base, env: {
     ...base.env, HARNESS_MCP_CATALOG: catalog, HARNESS_MCP_SERVER: 'fake',
   } } }) };
 };
 await s.initialize({cwd:process.cwd(),model:'claude-haiku-5-5',system_prompt:'stable-prefix',mcp_servers:harness()});
 const t=await s.sendTurn({prompt:'baseline',effort:'high',max_thinking_tokens:1024,mcp_servers:harness('first')});await t.completion;
 const before=events.length, summary=structuredClone(s.lastTurnSummary), id=s.sessionId;
 const result=await s.cacheKeepalive();
 assert.equal(result.usage.cache_read_input_tokens,2048);assert.equal(events.length,before);assert.deepEqual(s.lastTurnSummary,summary);assert.equal(s.sessionId,id);
 const [real,fork]=calls.map(c=>c.options);
 for(const k of ['cwd','systemPrompt','model','effort','maxThinkingTokens','tools','allowedTools','mcpServers','extraArgs','settingSources']) assert.deepEqual(fork[k],real[k],k);
 assert.equal(fork.resume,id);assert.equal(fork.forkSession,true);assert.equal(fork.persistSession,false);assert.equal(fork.env.CLAUDE_CODE_MAX_OUTPUT_TOKENS,'1025');
 assert.deepEqual(fork.mcpServers, harness('first'));
 assert.deepEqual(real.allowedTools, ['mcp__harness__*', 'mcp__fake__*']);
 // The Node bridge stays open but starts a new SDK query with the next catalog.
 await (await s.sendTurn({prompt:'after reconnect',mcp_servers:harness('changed')})).completion;
 assert.deepEqual(calls[2].options.mcpServers, harness('changed'));
 await (await s.sendTurn({prompt:'after disabling',mcp_servers:harness()})).completion;
 assert.deepEqual(calls[3].options.mcpServers, harness());
 assert.deepEqual(calls[3].options.allowedTools, ['mcp__harness__*']);
 await s.stop();
});
test('real turn waits for fork to drain and never runs concurrently',async()=>{
 let release,entered;const waiting=new Promise(r=>release=r),ready=new Promise(r=>entered=r);let calls=0,probing=false;
 const s=new ClaudeBridgeSession({selfCheckFn:check,sdkQuery:({options})=>(async function*(){calls++;if(options.forkSession){probing=true;entered();await waiting;probing=false;}else assert.equal(probing,false);yield*messages();})()});
 await s.initialize({cwd:process.cwd(),model:'claude-haiku-5-5'});await(await s.sendTurn({prompt:'baseline'})).completion;
 const probe=s.cacheKeepalive();await ready;const next=s.sendTurn({prompt:'real next'});await Promise.resolve();assert.equal(calls,2);await assert.rejects(s.cacheKeepalive(),/already running/);release();await probe;await(await next).completion;assert.equal(calls,3);await s.stop();
});

test('completed SDK recipe restores across bridge instances with rotated list-only credentials', async () => {
  const cwd = await mkdtemp(join(tmpdir(), 'keeper-prefix-'));
  const transcript_path = join(cwd, 'native.jsonl');
  const mcp_script = fileURLToPath(new URL('../../mcp/harness-tools.mjs', import.meta.url));
  const servers = [{name:'harness',always_load:true},{name:'extra',always_load:true}];
  const tools = [
    {name:'fixture',description:'stable tool',inputSchema:{type:'object',properties:{}}},
    {name:'mcp__extra__check',description:'stable extra tool',inputSchema:{type:'object',properties:{}}},
  ];
  const system_prompt = 'historical unique system prompt';
  const shape={system:[{type:'text',text:system_prompt}],tools:tools.map(({name,inputSchema,description}, i)=>({name:i===0?'mcp__harness__'+name:name,description,input_schema:inputSchema,eager_input_streaming:true}))};
  const rows=[{type:'api-request-shape',sessionId:sid,shapeHash:'shape',shape},
    {type:'api-request',sessionId:sid,shapeHash:'shape',params:{model:'claude-haiku-5-5'}},
    {type:'assistant',sessionId:sid,uuid:'a1'}];
  const write = () => writeFile(transcript_path, rows.map(x=>JSON.stringify(x)).join('\n')+'\n');
  const old = await openCacheCatalog(tools, servers, mcp_script);
  const a=new ClaudeBridgeSession({selfCheckFn:check,sdkQuery:()=> (async function*(){yield*messages();})()});
  let probes=0;
  const b=new ClaudeBridgeSession({selfCheckFn:check,sdkQuery:({options})=> (async function*(){
    probes++;
    assert.equal(options.resume,sid);assert.equal(options.persistSession,false);assert.equal(options.forkSession,true);
    assert.equal(options.systemPrompt,system_prompt);
    const original = old.mcpServers.harness.env;
    const fresh = options.mcpServers.harness.env;
    assert.notEqual(fresh.HARNESS_MCP_ENDPOINT,original.HARNESS_MCP_ENDPOINT);
    assert.notEqual(fresh.HARNESS_MCP_TOKEN,original.HARNESS_MCP_TOKEN);
    const wrong = await createMcpHandler({...fresh,HARNESS_MCP_TOKEN:original.HARNESS_MCP_TOKEN})({id:1,method:'tools/list'});
    assert.ok(wrong.error);
    for (const [i,name] of ['harness','extra'].entries()) {
      const rpc = createMcpHandler(options.mcpServers[name].env);
      const listed = await rpc({id:1,method:'tools/list'});
      assert.deepEqual(listed.result.tools,[{...tools[i],name:i===0?'fixture':'check'}]);
      const called = await rpc({id:2,method:'tools/call',params:{name:listed.result.tools[0].name}});
      assert.equal(called.result.isError,true);
    }
    yield* messages();
  })()});
  try {
    await write();
    await a.initialize({cwd,model:'claude-haiku-5-5',system_prompt,mcp_servers:old.mcpServers});
    await (await a.sendTurn({prompt:'real',effort:'low',max_thinking_tokens:0})).completion;
    const recipe = JSON.parse(JSON.stringify(await a.cacheBaseline({transcript_path})));
    await a.stop();
    assert.ok(recipe.options_digest);
    assert.doesNotMatch(JSON.stringify(recipe), /historical unique|HARNESS_MCP_TOKEN|127\.0\.0\.1|stable tool/);
    await b.initialize({cwd,model:'claude-haiku-5-5',session_id:sid});
    rows[2].uuid='rewound'; await write();
    await assert.rejects(b.restoreCacheBaseline({transcript_path,recipe,mcp_script}),{code:'KEEPALIVE_PREFIX_CHANGED'});
    await assert.rejects(b.cacheKeepalive(),{code:'KEEPALIVE_NO_BASELINE'});
    assert.equal(probes,0);
    rows[2].uuid='a1'; await write();
    await b.restoreCacheBaseline({transcript_path,recipe,mcp_script});
    assert.equal((await b.cacheKeepalive()).usage.cache_read_input_tokens,2048);
    assert.equal(probes,1);
  } finally { await a.stop();await b.stop();old.close();await rm(cwd,{recursive:true,force:true}); }
});
