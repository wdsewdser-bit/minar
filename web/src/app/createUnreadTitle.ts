import { onCleanup } from "solid-js";
import { formatDocumentTitle } from "../awayNotifyCore.ts";

/** The number of turns that ended while the tab was hidden, shown in its title. */
export function createUnreadTitle() {
  let count = 0;
  const base = typeof document !== "undefined" ? document.title.replace(/^\(\d+\)\s+/, "").trim() || "Minar" : "Minar";
  const set = (next: number) => {
    count = next;
    if (typeof document !== "undefined") document.title = formatDocumentTitle(base, count);
  };
  onCleanup(() => set(0));
  return { count: () => count, set };
}
