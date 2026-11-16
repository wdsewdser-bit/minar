import type { RevertMode } from "./types.ts";
/** 回退必须说明影响并明确确认 / Explain effects and require explicit confirmation before reverting. */
export function revertPrompt(mode:RevertMode,checkpoint:string):string {
 const effects={context_only:"只回退对话上下文，不修改文件 / Context only; files unchanged",files_only:"只恢复文件，不回退对话 / Files only; context unchanged",both:"同时回退对话和文件 / Revert both context and files"};
 return effects[mode]+"。目标 / Target: "+checkpoint+"。确认继续？ / Continue?";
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
export function permissionReplyFeedback(decision:string){return decision==="reject"?"拒绝已提交 / Rejection submitted":"批准已提交；若再次出现，请核对新请求 ID 和文件内容 / Approval submitted; verify any new request ID and content";}
export function requireCookie<T>(session:T|null):T{if(!session)throw new Error("配对凭据已提交，但登录 Cookie 未生效。请确认使用同一地址并允许本站 Cookie，再重新配对 / Pairing submitted but login cookie is missing; use the same host, allow cookies and pair again");return session;}
