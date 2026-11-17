import test,{after} from "node:test";import assert from "node:assert/strict";import {createServer} from "vite";import solid from "vite-plugin-solid";import {renderToString} from "solid-js/web";
const vite=await createServer({configFile:false,plugins:[solid({ssr:true})],server:{middlewareMode:true},appType:"custom"});after(()=>vite.close());const {ToolActivity,toolActivity}=await vite.ssrLoadModule("/src/ToolActivity.tsx");
test("native bridge tool lifecycle produces one safe card with output, also on replay",()=>{const events=[{type:"tool.state",data:{call_id:"native-1",name:"bash",state:"running",rationale:"中文命令"}},{type:"tool.state",data:{call_id:"native-1",name:"bash",state:"completed",output:"中文输出<script>bad</script>"}}];assert.equal(toolActivity(events).length,1);const html=renderToString(()=>ToolActivity({events}));assert.match(html,/bash/);assert.match(html,/中文输出/);assert.match(html,/completed/);assert(!html.includes("<script>"));assert.match(html,/中文命令/);});
test("subagent card renders tier, model, automatic tag and failure reason",()=>{
  const events=[
    {type:"tool.state",data:{call_id:"sub-1",name:"subagent",state:"running",tier:"med",automatic:true,brief:"Original user request: fix build"}},
    {type:"subagent.started",data:{call_id:"sub-1",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true}},
    {type:"tool.state",data:{call_id:"sub-1",name:"subagent",state:"failed",tier:"med",provider:"claude-bridge",model:"claude-sonnet-5-5",automatic:true,duration_ms:42,output:"子代理失败，主会话保持原模型继续；原因：reasoning_extraction"}}
  ];
  const items=toolActivity(events);
  assert.equal(items.length,1);
  assert.equal(items[0].model,"claude-sonnet-5-5");
  const html=renderToString(()=>ToolActivity({events}));
  assert.match(html,/subagent-card/);
  assert.match(html,/claude-sonnet-5-5/);
  assert.match(html,/防滑坡/);
  assert.match(html,/reasoning_extraction/);
  assert.match(html,/42 ms/);
});
