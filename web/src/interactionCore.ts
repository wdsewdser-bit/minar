import type { DurableEvent, RevertMode } from "./types.ts";
/**
 * 最新一次上下文回退之后还没发消息时可撤销；与服务端判定一致，只用于决定是否显示入口
 * An unsent context-only revert can be undone; mirrors the server check and only drives the entry point.
 */
export function undoableRevert(events: DurableEvent[]): boolean {
 for(let i=events.length-1;i>=0;i--){
  const event=events[i];
  if(event.type==="input.enqueued"||event.type==="run.started")return false;
  if(event.type!=="context.activated")continue;
  const op=event.operation_id;
  return event.data.reason==="revert"&&!!op&&!op.startsWith("undo:")&&!events.some(e=>e.operation_id===op&&e.type==="file.change");
 }
 return false;
}
/** 回退必须说明影响并明确确认 / Explain effects and require explicit confirmation before reverting. */
export function revertPrompt(mode:RevertMode,checkpoint:string):string {
 const effects={context_only:"只回退对话上下文，不修改文件",files_only:"只恢复文件，不回退对话",both:"同时回退对话和文件"};
 return effects[mode]+"。目标："+checkpoint+"。确认继续？";
}
export async function confirmedRevert(mode:RevertMode,checkpoint:string,confirm:(message:string)=>boolean,apply:()=>Promise<void>):Promise<boolean>{
 if(!confirm(revertPrompt(mode,checkpoint)))return false;await apply();return true;
}
/** 多次入口共用一个请求，避免首次请求与 bootstrap 争用 / Share one request across clicks/bootstrap. */
export function singleFlight<T>(action:()=>Promise<T>):()=>Promise<T>{let pending:Promise<T>|null=null;return()=>{if(pending)return pending;pending=action().finally(()=>{pending=null;});return pending;};}
/** options 异步到达后重新应用受控值 / Reapply a controlled value after asynchronous options arrive. */
export function syncSelection(select:{value:string;options:ArrayLike<{value:string;selected:boolean}>},value:string):void {
 for(const option of Array.from(select.options))option.selected=option.value===value;select.value=value;
}
/** 旧 Cookie 探测不得覆盖较新的登录结果 / Stale cookie probes must not overwrite a newer login attempt. */
export class AuthGeneration {private version=0;begin(){return ++this.version;}current(){return this.version;}isCurrent(version:number){return version===this.version;}}
/** Subscription delivery may lag a successful mutation acknowledgement. Never reuse an older CAS seq. */
export class SessionRevisions {
 private accepted=new Map<string,string>();
 next(id:string, observed:string){const known=this.accepted.get(id)??"0";return BigInt(known)>BigInt(observed)?known:observed;}
 acknowledge(id:string, seq:string){this.accepted.set(id,this.next(id,seq));}
}
export function permissionReplyFeedback(decision:string){return decision==="reject"?"拒绝已提交":"批准已提交；若再次出现，请核对新请求 ID 和文件内容";}
export function requireCookie<T>(session:T|null):T{if(!session)throw new Error("配对凭据已提交，但登录 Cookie 未生效。请确认使用同一地址并允许本站 Cookie，再重新配对");return session;}

export interface SessionChoiceOverride {
  target: import("./types.ts").TierBindingTarget;
  seq: string;
}

export function compareSeq(a: string | undefined, b: string | undefined): number {
  const ba = BigInt(a && /^\d+$/.test(a) ? a : "0");
  const bb = BigInt(b && /^\d+$/.test(b) ? b : "0");
  return ba < bb ? -1 : ba > bb ? 1 : 0;
}

export function isChoiceOverrideActive(
  override: SessionChoiceOverride | undefined,
  sessionLastSeq: string | undefined,
): override is SessionChoiceOverride {
  if (!override) return false;
  return compareSeq(sessionLastSeq, override.seq) < 0;
}
