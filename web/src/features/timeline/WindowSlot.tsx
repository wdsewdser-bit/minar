import { batch, createEffect, createSignal, type JSX, on, onCleanup, onMount, Show } from "solid-js";
import { adjustTimelineScroll, isTimelineFollowing, TIMELINE_UNFOLLOW_EVENT } from "./followScroll.ts";
import { SLOT_MARGIN_PX, type SlotWindow } from "./renderWindow.ts";

/** One IntersectionObserver per scroll container; batch reads before writes to avoid layout thrashing. */
interface SlotObserverRecord {
  el: HTMLElement;
  isMounted: () => boolean;
  isPinned: () => boolean;
  setNear: (near: boolean) => void;
  setMounted: (mounted: boolean) => void;
  win: () => SlotWindow;
  id: () => string;
}

const slotObservers = new WeakMap<
  HTMLElement,
  { io: IntersectionObserver; records: Map<Element, SlotObserverRecord> }
>();

function observeSlot(root: HTMLElement, record: SlotObserverRecord): () => void {
  let shared = slotObservers.get(root);
  if (!shared) {
    const records = new Map<Element, SlotObserverRecord>();
    const io = new IntersectionObserver(
      (entries) => {
        // Phase 1: READS ONLY (use entry.boundingClientRect to avoid forced synchronous reflows).
        const toMount: Array<{ rec: SlotObserverRecord; slotTop: number; oldHeight: number }> = [];
        const toUnmount: Array<{ rec: SlotObserverRecord; height: number }> = [];
        for (const entry of entries) {
          const rec = records.get(entry.target);
          if (!rec) continue;
          rec.setNear(entry.isIntersecting);
          if (entry.isIntersecting) {
            if (!rec.isMounted()) {
              toMount.push({
                rec,
                slotTop: entry.boundingClientRect.top,
                oldHeight: entry.boundingClientRect.height,
              });
            }
          } else if (rec.isMounted() && !rec.isPinned() && !rec.el.querySelector(".history-jump-focus")) {
            toUnmount.push({ rec, height: entry.boundingClientRect.height });
          }
        }
        if (toMount.length === 0 && toUnmount.length === 0) return;
        const viewTop = toMount.length > 0 ? root.getBoundingClientRect().top : 0;
        const atBottom =
          toMount.length > 0 &&
          isTimelineFollowing(root) &&
          root.scrollHeight - root.clientHeight - root.scrollTop <= 4;

        // Phase 2: WRITES ONLY inside one Solid batch.
        batch(() => {
          for (const item of toUnmount) {
            item.rec.win().unmount(item.rec.id(), item.height);
            item.rec.setMounted(false);
          }
          for (const item of toMount) {
            item.rec.setMounted(true);
          }
        });

        // Phase 3: SINGLE post-mount measure pass & single scrollTop write.
        if (toMount.length > 0) {
          let totalAdjust = 0;
          for (const item of toMount) {
            totalAdjust += item.rec
              .win()
              .mount(item.rec.id(), item.rec.el.getBoundingClientRect().height, item.slotTop, viewTop, item.oldHeight);
          }
          if (atBottom) adjustTimelineScroll(root, root.scrollHeight);
          else if (totalAdjust) adjustTimelineScroll(root, Math.max(0, root.scrollTop + totalAdjust));
        }
      },
      { root, rootMargin: `${SLOT_MARGIN_PX}px 0px` },
    );
    shared = { io, records };
    slotObservers.set(root, shared);
  }
  const current = shared;
  current.records.set(record.el, record);
  current.io.observe(record.el);
  return () => {
    current.io.unobserve(record.el);
    current.records.delete(record.el);
  };
}

/**
 * Synchronously mount unmounted slots near the viewport (eliminates placeholder flash after prepending older
 * history).
 */
export function revealNearSlots(root: HTMLElement, marginAbove = 800, marginBelow = 200): number {
  const shared = slotObservers.get(root);
  if (!shared) return 0;
  const view = root.getBoundingClientRect();
  const minTop = view.top - marginAbove;
  const maxBottom = view.bottom + marginBelow;
  const toMount: SlotObserverRecord[] = [];
  for (const rec of shared.records.values()) {
    if (rec.isMounted()) continue;
    const rect = rec.el.getBoundingClientRect();
    if (rect.bottom >= minTop && rect.top <= maxBottom) {
      toMount.push(rec);
    }
  }
  if (toMount.length === 0) return 0;
  batch(() => {
    for (const rec of toMount) {
      rec.setNear(true);
      rec.setMounted(true);
    }
  });
  for (const rec of toMount) {
    rec.win().record(rec.id(), rec.el.getBoundingClientRect().height);
  }
  return toMount.length;
}

const SLOT_REVEAL_EVENT = "minar-slot-reveal";

/** Find a message node; a windowed placeholder is rendered synchronously first. */
export function revealMessage(root: ParentNode, messageId: string): HTMLElement | null {
  // A jump leaves bottom-follow; signal it before reveal so growth does not snap back.
  (root instanceof Element ? root.closest(".messages-scroll") : null)?.dispatchEvent(
    new Event(TIMELINE_UNFOLLOW_EVENT),
  );
  const selector = `[data-message-id="${CSS.escape(messageId)}"]`;
  const first = root.querySelector<HTMLElement>(selector);
  if (!first?.classList.contains("msg-slot-idle")) return first;
  first.parentElement?.dispatchEvent(new Event(SLOT_REVEAL_EVENT));
  return (
    [...root.querySelectorAll<HTMLElement>(selector)].find((el) => !el.classList.contains("msg-slot-idle")) ??
    root.querySelector<HTMLElement>(selector)
  );
}

/**
 * One timeline slot: content renders near the viewport and collapses to a same-height placeholder (keeping
 * data-message-id so history jumps still land) when far away. Tail and running turns stay mounted; SSR
 * renders everything.
 */
export function WindowSlot(props: {
  id: string;
  win: SlotWindow;
  initial: boolean;
  pinned: boolean;
  children: JSX.Element;
}) {
  if (typeof IntersectionObserver === "undefined") return <div class="msg-slot">{props.children}</div>;
  const [mounted, setMounted] = createSignal(props.initial || props.pinned);
  // Keep the last intersection independent of pinning: unpinning produces no new IO event.
  let near = props.initial;
  let el!: HTMLDivElement;
  let root: HTMLElement | null = null;
  const show = () => {
    if (mounted()) return;
    const rect = el.getBoundingClientRect();
    const slotTop = rect.top;
    const oldHeight = rect.height;
    const viewTop = root ? root.getBoundingClientRect().top : 0;
    // While following the bottom, stay at the bottom after the change.
    const atBottom = !!root && isTimelineFollowing(root) && root.scrollHeight - root.clientHeight - root.scrollTop <= 4;
    setMounted(true);
    const adjust = props.win.mount(props.id, el.getBoundingClientRect().height, slotTop, viewTop, oldHeight);
    if (!root) return;
    if (atBottom) adjustTimelineScroll(root, root.scrollHeight);
    else if (adjust) adjustTimelineScroll(root, Math.max(0, root.scrollTop + adjust));
  };
  const hide = () => {
    // Keep a just-revealed jump target; a stale "far" IO callback can arrive after reveal.
    if (!mounted() || props.pinned || el.querySelector(".history-jump-focus")) return;
    props.win.unmount(props.id, el.getBoundingClientRect().height);
    setMounted(false);
  };
  onMount(() => {
    root = el.closest<HTMLElement>(".messages-scroll");
    // Synchronous reveal for jumps.
    el.addEventListener(SLOT_REVEAL_EVENT, show);
    onCleanup(() => el.removeEventListener(SLOT_REVEAL_EVENT, show));
    if (!root) {
      setMounted(true);
      return;
    }
    onCleanup(
      observeSlot(root, {
        el,
        isMounted: mounted,
        isPinned: () => props.pinned,
        setNear: (isNear) => {
          near = isNear;
        },
        setMounted,
        win: () => props.win,
        id: () => props.id,
      }),
    );
    createEffect(
      on(
        () => props.pinned,
        (pinned) => {
          if (pinned) show();
          else if (!near) hide();
        },
        { defer: true },
      ),
    );
  });
  return (
    <div class="msg-slot" ref={el} data-slot={mounted() ? "live" : "idle"}>
      <Show
        when={mounted()}
        fallback={
          <div
            class="msg-slot-idle"
            data-message-id={props.id}
            style={{ height: `${props.win.placeholder(props.id)}px` }}
          />
        }
      >
        {props.children}
      </Show>
    </div>
  );
}
