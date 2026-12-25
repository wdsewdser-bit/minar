import { onCleanup, onMount } from "solid-js";
import type { createAuth } from "../features/auth/createAuth.ts";
import { watchLoginFragments } from "../features/auth/pairing.ts";
import type { ComposerDrafts } from "../features/composer/composerDrafts.ts";
import { t } from "../i18n/translate.ts";
import { applyTheme } from "../lib/prefs.ts";
import { visibleTimer } from "../lib/visibility.ts";
import type { HarnessRpcClient } from "../rpc/client.ts";
import { nextUnreadCount } from "./awayNotify.ts";
import type { createUnreadTitle } from "./createUnreadTitle.ts";

const LOGIN_REFRESH_MS = 12 * 60 * 60 * 1000;

/** What the page as a whole answers to: the start, the theme of the system, the network, and being shown, hidden or left. */
export function createPageLifecycle(deps: {
  client: HarnessRpcClient;
  auth: Pick<ReturnType<typeof createAuth>, "pairWith" | "readLogin" | "refreshLogin" | "retryLogin" | "setPairError">;
  unread: ReturnType<typeof createUnreadTitle>;
  composerDrafts: ComposerDrafts;
  /** Leaving the page now would lose something. */
  unsaved: () => boolean;
}) {
  const { client, auth, unread, composerDrafts, unsaved } = deps;
  onMount(async () => {
    applyTheme();
    const media = typeof matchMedia === "function" ? matchMedia("(prefers-color-scheme: light)") : null;
    const onScheme = () => applyTheme();
    media?.addEventListener("change", onScheme);
    const beforeUnload = (e: BeforeUnloadEvent) => {
      if (!unsaved()) return;
      e.preventDefault();
      e.returnValue = "";
    };
    window.addEventListener("beforeunload", beforeUnload);

    const fragments = watchLoginFragments(window, auth.pairWith, async () => {
      auth.setPairError(t("This pairing link has expired or was used already"));
      return auth.readLogin();
    });
    const stopLoginTimer = visibleTimer(() => void auth.refreshLogin(), LOGIN_REFRESH_MS);
    const wake = () => {
      client.wake();
      auth.retryLogin();
    };
    const visible = () => {
      if (document.visibilityState === "visible" || !document.hidden) {
        unread.set(nextUnreadCount(unread.count(), { hidden: false, decision: null }));
        wake();
      } else composerDrafts.flush();
    };
    document.addEventListener("visibilitychange", visible);
    window.addEventListener("pagehide", composerDrafts.flush);
    window.addEventListener("online", wake);

    onCleanup(() => {
      client.disconnect();
      media?.removeEventListener("change", onScheme);
      window.removeEventListener("beforeunload", beforeUnload);
      fragments.dispose();
      stopLoginTimer();
      document.removeEventListener("visibilitychange", visible);
      window.removeEventListener("pagehide", composerDrafts.flush);
      window.removeEventListener("online", wake);
    });

    if (!(await fragments.initial)) void auth.refreshLogin();
  });
}
