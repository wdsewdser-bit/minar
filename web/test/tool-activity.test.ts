import test,{after} from "node:test";import assert from "node:assert/strict";import {createServer} from "vite";import solid from "vite-plugin-solid";import {renderToString} from "solid-js/web";
const vite=await createServer({configFile:false,plugins:[solid({ssr:true})],server:{middlewareMode:true},appType:"custom"});after(()=>vite.close());const {ToolActivity,toolActivity}=await vite.ssrLoadModule("/src/ToolActivity.tsx");
test("native bridge tool lifecycle produces one safe card with output, also on replay",()=>{const events=[{type:"tool.state",data:{call_id:"native-1",name:"bash",state:"running",rationale:"中文命令"}},{type:"tool.state",data:{call_id:"native-1",name:"bash",state:"completed",output:"中文输出<script>bad</script>"}}];assert.equal(toolActivity(events).length,1);const html=renderToString(()=>ToolActivity({events}));assert.match(html,/bash/);assert.match(html,/中文输出/);assert.match(html,/completed/);assert(!html.includes("<script>"));assert.match(html,/中文命令/);});
test("subagent card renders tier, model, automatic tag and separated trigger vs failure reason",()=>{
  const events=[
    {type:"tool.state",data:{call_id:"sub-1",name:"subagent",state:"running",tier:"med",automatic:true,trigger_reason:"连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT",brief:"Original user request: fix build"}},
    {type:"subagent.started",data:{call_id:"sub-1",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true}},
    {type:"subagent.failed",data:{call_id:"sub-1",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true,duration_ms:42,error:"reasoning_extraction"}},
    {type:"tool.state",data:{call_id:"sub-1",name:"subagent",state:"failed",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true,duration_ms:42,output:"子代理失败，主会话保持原模型继续；原因：reasoning_extraction"}}
  ];
  const items=toolActivity(events);
  assert.equal(items.length,1);
  assert.equal(items[0].model,"claude-sonnet-5-5");
  const html=renderToString(()=>ToolActivity({events}));
  assert.match(html,/subagent-card/);
  assert.match(html,/claude-sonnet-5-5/);
  assert.match(html,/防滑坡/);
  assert.match(html,/触发原因 \/ Trigger/);
  assert.match(html,/失败原因 \/ Failure/);
  assert.match(html,/reasoning_extraction/);
  assert.match(html,/42 ms/);
});
test("subagent.completed event updates card state and separates trigger from conclusion",()=>{
  const events=[
    {type:"tool.state",data:{call_id:"sub-2",name:"subagent",state:"running",tier:"med",automatic:true,trigger_reason:"连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT",brief:"Consecutive failed tool operations: BASH_NON_ZERO_EXIT"}},
    {type:"subagent.started",data:{call_id:"sub-2",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true}},
    {type:"subagent.completed",data:{call_id:"sub-2",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true,duration_ms:1234,summary:"Use python3 instead of node.",usage:{input_tokens:500,output_tokens:60}}},
  ];
  const items=toolActivity(events);
  assert.equal(items.length,1);
  assert.equal(items[0].state,"completed");
  const html=renderToString(()=>ToolActivity({events}));
  assert.match(html,/subagent · med · claude-sonnet-5-5 · 防滑坡 · completed/);
  assert.match(html,/触发原因 \/ Trigger/);
  assert.match(html,/连续 2 次工具失败：BASH_NON_ZERO_EXIT → BASH_NON_ZERO_EXIT/);
  assert.match(html,/子代理结论 \/ Conclusion/);
  assert.match(html,/Use python3 instead of node./);
  assert.match(html,/1234 ms/);
  assert.match(html,/in 500 · out 60/);
  const triggerIdx=html.indexOf("subagent-trigger");
  const conclusionIdx=html.indexOf("subagent-conclusion");
  assert.ok(triggerIdx>=0&&conclusionIdx>triggerIdx);
});
test("prefetch uses its own trigger label",()=>{const html=renderToString(()=>ToolActivity({events:[{type:"subagent.started",data:{call_id:"prefetch",automatic:true,trigger:"prefetch",trigger_reason:"decision API"}}]}));assert.match(html,/预取调查/);assert(!html.includes("防滑坡"));});
