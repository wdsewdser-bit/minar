declare const __HARNESS_WEB_COMMIT__: string;
export const webCommit = typeof __HARNESS_WEB_COMMIT__ === "undefined" ? "unknown" : __HARNESS_WEB_COMMIT__;
export function buildWarning(web: string, backend: unknown): string {
  if (web === "dev") return "";
  if (typeof backend !== "string" || backend === "unknown" || web === "unknown") return "网页版本无法核对，请刷新确认";
  if (web.includes("-dirty") || backend.includes("-dirty")) return "网页或部署版本含未提交构建，无法确认版本一致";
  return web === backend
    ? ""
    : "网页版本不一致：当前 " + web.slice(0, 8) + "，已发布 " + backend.slice(0, 8) + "。请刷新网页";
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
  } catch {
    /* guard was unavailable */
  }
}

export function watchBuildVisibility(
  page: Pick<Document, "visibilityState" | "addEventListener" | "removeEventListener">,
  check: () => void,
) {
  const onChange = () => {
    if (page.visibilityState === "visible") check();
  };
  page.addEventListener("visibilitychange", onChange);
  return () => page.removeEventListener("visibilitychange", onChange);
}

/** Re-check on mount, reconnect and when the tab returns to the foreground. Ignore superseded HTTP responses. */
export function createBuildVersionCheck(
  web: string,
  onResult: (warning: string, target?: string) => void,
  request: typeof fetch = fetch,
) {
  let pending: AbortController | undefined;
  const cancel = () => {
    pending?.abort();
    pending = undefined;
  };
  return {
    cancel,
    async check() {
      cancel();
      if (web === "dev") return;
      const own = new AbortController();
      pending = own;
      try {
        const response = await request("/healthz", { cache: "no-store", signal: own.signal });
        if (!response.ok) throw new Error("Cannot read build version");
        const info = await response.json();
        if (pending === own) {
          const deployed: unknown = info.frontend_commit ?? info.backend_commit;
          if (knownCommit(web) && web === deployed) confirmBuildLoaded(web);
          onResult(buildWarning(web, deployed), reloadTarget(web, deployed));
        }
      } catch {
        if (pending === own) onResult("构建版本检查失败，重连后会重新检查");
      } finally {
        if (pending === own) pending = undefined;
      }
    },
  };
}
