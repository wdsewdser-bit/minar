export type ChildTab = "log" | "ledger";

/** The scroll container of the detail view. */
export function childScroller() {
  return typeof document === "undefined" ? null : document.querySelector<HTMLElement>("[data-agent-scroll]");
}

export function childNearBottom(el: HTMLElement | null) {
  return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 80;
}

/** Shows new events and keeps a reader at the end of the log there. Measures first, because new rows change the range. */
export function followChildSessionEvents(
  update: () => void,
  isCurrentLog: () => boolean,
  scrollBottom: () => void,
  showLatest: () => void,
) {
  const nearBottom = childNearBottom(childScroller());
  update();
  if (!isCurrentLog()) return;
  if (nearBottom)
    requestAnimationFrame(() => {
      if (isCurrentLog()) scrollBottom();
    });
  else showLatest();
}
