import test from "node:test";import assert from "node:assert/strict";
import {toolEventsForMessage} from "../src/toolTimeline.ts";
import type {DurableEvent} from "../src/types.ts";
test("prefetch before run.started belongs below second user message on live and replay",()=>{
 const e=(seq:number,type:string,data:Record<string,unknown>)=>({seq:String(seq),type,data} as DurableEvent);
 const events=[e(1,"input.enqueued",{message_id:"u1"}),e(2,"tool.state",{call_id:"bash",name:"bash"}),e(3,"input.enqueued",{message_id:"u2"}),e(4,"subagent.started",{call_id:"pf"}),e(5,"subagent.completed",{call_id:"pf"}),e(6,"run.started",{})];
 assert.deepEqual(toolEventsForMessage(events,"u1").map(e=>e.data.call_id),["bash"]);
 assert.deepEqual(toolEventsForMessage(events,"u2").map(e=>e.data.call_id),["pf","pf"]);
 assert.deepEqual(toolEventsForMessage([...events].reverse(),"u2"),events.slice(3,5));
});
