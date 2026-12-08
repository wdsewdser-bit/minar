declare const __HARNESS_WEB_COMMIT__:string;
export const webCommit=typeof __HARNESS_WEB_COMMIT__==="undefined"?"unknown":__HARNESS_WEB_COMMIT__;
export function buildWarning(web:string,backend:unknown):string {
 if(web==="dev")return "";
 if(typeof backend!=="string"||backend==="unknown"||web==="unknown")return "前后端版本无法核对，请确认使用同一构建";
 if(web.includes("-dirty")||backend.includes("-dirty"))return "前后端包含未提交构建，无法确认版本一致；请使用同一已提交版本";
 return web===backend?"":"前后端版本不一致：网页 "+web.slice(0,8)+"，服务 "+backend.slice(0,8)+"。请使用同一版本并刷新";
}

/** Re-check on mount and each successful RPC connection. Ignore superseded HTTP responses. */
export function createBuildVersionCheck(
  web: string,
  setWarning: (warning: string) => void,
  request: typeof fetch = fetch,
) {
  let pending: AbortController | undefined;
  const cancel = () => { pending?.abort(); pending = undefined; };
  return {
    cancel,
    async check() {
      cancel();
      const own = new AbortController();
      pending = own;
      try {
        const response = await request("/healthz", { cache: "no-store", signal: own.signal });
        if (!response.ok) throw new Error("Cannot read build version");
        const info = await response.json();
        if (pending === own) setWarning(buildWarning(web, info.backend_commit));
      } catch {
        if (pending === own) setWarning("构建版本检查失败，重连后会重新检查");
      } finally {
        if (pending === own) pending = undefined;
      }
    },
  };
}
