declare const __HARNESS_WEB_COMMIT__:string;
export const webCommit=typeof __HARNESS_WEB_COMMIT__==="undefined"?"unknown":__HARNESS_WEB_COMMIT__;
export function buildWarning(web:string,backend:unknown):string {
 if(web==="dev")return "";
 if(typeof backend!=="string"||backend==="unknown"||web==="unknown")return "前后端版本无法核对，请确认使用同一构建";
 if(web.includes("-dirty")||backend.includes("-dirty"))return "前后端包含未提交构建，无法确认版本一致；请使用同一已提交版本";
 return web===backend?"":"前后端版本不一致：网页 "+web.slice(0,8)+"，服务 "+backend.slice(0,8)+"。请使用同一版本并刷新";
}

/** Reload only for two identified, clean builds; unknown/dirty warnings stay manual. */
function knownCommit(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{40}$/i.test(value);
}
export function reloadTarget(web: string, backend: unknown): string | undefined {
  return knownCommit(web) && knownCommit(backend) && web !== backend ? backend : undefined;
}

const reloadKey = "minar.auto-reload-target";
type ReloadStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

/** A stale HTML response must not cause a second reload in the same tab. */
export function claimBuildReload(target: string, storage: () => ReloadStorage = () => sessionStorage): boolean {
  try {
    const tab = storage();
    if (tab.getItem(reloadKey) === target) return false;
    tab.setItem(reloadKey, target);
    return true;
  } catch {
    // Without a persistent guard, preserve the manual button.
    return false;
  }
}

export function confirmBuildLoaded(commit: string, storage: () => ReloadStorage = () => sessionStorage): void {
  try {
    const tab = storage();
    if (tab.getItem(reloadKey) === commit) tab.removeItem(reloadKey);
  } catch { /* guard was unavailable */ }
}

/** Re-check on mount and each successful RPC connection. Ignore superseded HTTP responses. */
export function createBuildVersionCheck(
  web: string,
  onResult: (warning: string, target?: string) => void,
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
        if (pending === own) {
          const backend: unknown = info.backend_commit;
          if (knownCommit(web) && web === backend) confirmBuildLoaded(web);
          onResult(buildWarning(web, backend), reloadTarget(web, backend));
        }
      } catch {
        if (pending === own) onResult("构建版本检查失败，重连后会重新检查");
      } finally {
        if (pending === own) pending = undefined;
      }
    },
  };
}
