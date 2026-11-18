import type {DurableEvent} from "./types.ts";

// A consultation starts before run.started, so run_id cannot identify its turn.
// Anchor the whole call lifecycle to the durable input.enqueued event instead.
export function toolEventsForMessage(events:DurableEvent[], messageId:string):DurableEvent[] {
  let owner="";
  const owners=new Map<string,string>();
  const inputs=new Map<string,string>();
  return [...events].sort((a,b)=>BigInt(a.seq??"0")<BigInt(b.seq??"0")?-1:BigInt(a.seq??"0")>BigInt(b.seq??"0")?1:0).filter(e=>{
    if(e.type==="input.enqueued") {
      owner=String(e.data.message_id??e.data.input_id??"");
      if(typeof e.data.input_id==="string")inputs.set(e.data.input_id,owner);
    }
    // Timing has no tool call; input_id also keeps a late completion on its own turn.
    if(e.type==="prefetch.timing"||((e.type==="prefetch.completed"||e.type==="prefetch.timeout"||e.type==="prefetch.cost_estimate"||e.type==="prefetch.auto_off")&&typeof e.data.input_id==="string"))return inputs.get(String(e.data.input_id))===messageId;
    if(e.type==="tier.decision")return e.data.message_id===messageId || inputs.get(String(e.data.input_id))===messageId;
    const call=e.data.call_id;
    if(typeof call!=="string" || !(e.type==="tool.state"||e.type==="prefetch.progress"||e.type.startsWith("subagent.")))return false;
    if(!owners.has(call))owners.set(call,owner);
    return owners.get(call)===messageId;
  });
}
