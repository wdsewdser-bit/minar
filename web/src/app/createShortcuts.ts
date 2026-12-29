import { onCleanup, onMount } from "solid-js";
import { inspectorOpenPref, setInspectorOpenPref, setSidebarCollapsed, sidebarCollapsed } from "../lib/prefs.ts";

/** Keys that work everywhere in the app. Each action returns false where the browser should keep the key. */
export function createShortcuts(deps: {
  view: () => "chat" | "settings";
  ready: () => boolean;
  /** The login page or a dialog is in front. */
  blocked: () => boolean;
  activeSessionId: () => string | null;
  openFind: () => void;
  historySearchAvailable: () => boolean;
  openHistorySearch: () => void;
  openCreateModal: () => void;
  togglePalette: () => void;
}) {
  const inChat = () => deps.view() === "chat";
  const actions: Record<string, () => boolean> = {
    f: () => {
      if (!inChat() || !deps.activeSessionId()) return false;
      deps.openFind();
      return true;
    },
    "shift+f": () => {
      if (!inChat() || !deps.ready() || !deps.historySearchAvailable()) return false;
      deps.openHistorySearch();
      return true;
    },
    "shift+o": () => {
      if (inChat() && deps.ready()) deps.openCreateModal();
      return true;
    },
    b: () => {
      setSidebarCollapsed(!sidebarCollapsed());
      return true;
    },
    k: () => {
      deps.togglePalette();
      return true;
    },
    j: () => {
      if (inChat() && deps.activeSessionId()) setInspectorOpenPref(!inspectorOpenPref());
      return true;
    },
  };
  const onKeyDown = (e: KeyboardEvent) => {
    if (!(e.ctrlKey || e.metaKey) || e.altKey || e.isComposing) return;
    const action = actions[(e.shiftKey ? "shift+" : "") + e.key.toLowerCase()];
    if (action && !deps.blocked() && action()) e.preventDefault();
  };
  onMount(() => {
    window.addEventListener("keydown", onKeyDown);
    onCleanup(() => window.removeEventListener("keydown", onKeyDown));
  });
}
