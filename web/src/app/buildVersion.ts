import { t } from "../i18n/translate.ts";

declare const __HARNESS_WEB_COMMIT__: string;
export const webCommit = typeof __HARNESS_WEB_COMMIT__ === "undefined" ? "unknown" : __HARNESS_WEB_COMMIT__;
export function buildWarning(web: string, backend: unknown): string {
  if (web === "dev") return "";
  if (typeof backend !== "string" || backend === "unknown" || web === "unknown")
    return t("The version of this page cannot be checked. Reload it to be sure");
  if (web.includes("-dirty") || backend.includes("-dirty"))
    return t("The page or the server has changes that are not committed, so their versions cannot be compared");
  return web === backend
    ? ""
    : t("This page is {page}, but the server is {server}. Reload the page", {
        page: web.slice(0, 8),
        server: backend.slice(0, 8),
      });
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
        if (pending === own)
          onResult(t("The version could not be checked. It is checked again after the next connection"));
      } finally {
        if (pending === own) pending = undefined;
      }
    },
  };
}
