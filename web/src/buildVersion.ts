declare const __HARNESS_WEB_COMMIT__:string;
export const webCommit=typeof __HARNESS_WEB_COMMIT__==="undefined"?"unknown":__HARNESS_WEB_COMMIT__;
export function buildWarning(web:string,backend:unknown):string {
 if(typeof backend!=="string"||backend==="unknown"||web==="unknown")return "前后端版本无法核对，请确认使用同一构建 / Build versions could not be verified.";
 if(web.includes("-dirty")||backend.includes("-dirty"))return "前后端包含未提交构建，无法确认版本一致；请使用同一已提交版本 / Uncommitted build; version consistency is not guaranteed.";
 return web===backend?"":"前后端版本不一致：网页 "+web.slice(0,8)+"，服务 "+backend.slice(0,8)+"。请使用同一版本并刷新 / Frontend/backend build mismatch.";
}
