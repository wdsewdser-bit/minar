import { createEffect, createSignal, onCleanup, onMount } from "solid-js";
import { claimBuildReload, createBuildVersionCheck, watchBuildVisibility, webCommit } from "../buildVersion.ts";

/** Compares this page with the build of the server: warns about a difference, and reloads once nothing can be lost. */
export function createBuildReload(idle: () => boolean) {
  const [mismatch, setMismatch] = createSignal("");
  const [target, setTarget] = createSignal<string>();
  const version = createBuildVersionCheck(webCommit, (warning, next) => {
    setMismatch(warning);
    setTarget(next);
  });
  const check = () => void version.check();
  onMount(() => {
    onCleanup(watchBuildVisibility(document, check));
    check();
  });
  onCleanup(version.cancel);
  createEffect(() => {
    const next = target();
    if (next && idle() && claimBuildReload(next)) window.location.reload();
  });
  return {
    mismatch,
    check,
    /** What a lost connection said about the build no longer counts. */
    forget: () => {
      version.cancel();
      setTarget(undefined);
    },
  };
}
