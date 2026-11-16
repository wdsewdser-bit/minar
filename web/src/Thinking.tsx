import { Show } from "solid-js";
export function Thinking(props: {reasoning?:string; tokens?:number; backend?:string; model?:string; live?:boolean}) {
  const claude=()=>props.backend==="claude-bridge" || /^(claude-|haiku$|sonnet$|opus$)/.test(props.model??"");
  return <Show when={props.reasoning} fallback={<Show when={(props.tokens??0)>0} fallback={<Show when={claude()}><span class="muted small">此回合供应商未返回思考正文 / No thinking text was returned for this turn</span></Show>}><span class="muted small">已思考 {props.tokens} tokens</span></Show>}>
    <details open={props.live}><summary>思考过程 / Thinking</summary><pre>{props.reasoning}</pre></details>
  </Show>;
}
