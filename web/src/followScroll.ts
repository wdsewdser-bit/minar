export interface ScrollView { scrollTop: number; scrollHeight: number; clientHeight: number; }

/** Keep the pre-growth follow intent, never infer it from the new height. */
export class TimelineFollow {
  following = true;
  private lastTop = 0;
  private lastBottom = 0;

  get trackedTop(): number {
    return this.lastTop;
  }

  onScroll(view: ScrollView) {
    const top = view.scrollTop;
    const bottom = view.scrollHeight - view.clientHeight;
    // The user may reach the previous bottom just before a new part grows
    // the DOM. Only downward motion that lands near that previous bottom
    // (never a large downward scrollTop compensation from prepended history)
    // qualifies as a return to bottom.
    const nearCurrentBottom = bottom - top <= 48;
    const reachedPreviousBottom = top > this.lastTop && this.lastBottom - top <= 48 && top <= this.lastBottom + 48;
    if (nearCurrentBottom || reachedPreviousBottom) this.following = true;
    else if (top < this.lastTop) this.following = false;
    this.lastTop = top;
  }

  /** A programmatic jump: stop following and forget the stale bottom so the jump is not read as a return to it. */
  release() {
    this.following = false;
    this.lastBottom = Number.POSITIVE_INFINITY;
  }

  /** Sync tracked coordinates after a programmatic scrollTop adjustment without changing follow intent. */
  sync(view: ScrollView) {
    this.lastTop = view.scrollTop;
    this.lastBottom = view.scrollHeight - view.clientHeight;
  }

  /** Programmatically adjust scrollTop (e.g. prepending older history or slot height compensation). */
  adjust(view: ScrollView, nextTop: number, options?: { unfollow?: boolean }) {
    if (options?.unfollow) this.release();
    view.scrollTop = nextTop;
    this.sync(view);
  }

  /** Reset follow state when switching to a different timeline/session. */
  reset(view?: ScrollView) {
    this.following = true;
    if (view) this.sync(view);
    else {
      this.lastTop = 0;
      this.lastBottom = 0;
    }
  }

  onGrowth(view: ScrollView) {
    // A layout notification can precede the scroll event for the same frame.
    if (view.scrollTop !== this.lastTop) this.onScroll(view);
    this.lastBottom = view.scrollHeight - view.clientHeight;
    if (!this.following) return;
    view.scrollTop = view.scrollHeight;
    this.lastTop = view.scrollTop;
  }
}

/** Programmatic jumps (find, history search) dispatch this on the scroll container to leave bottom-follow. */
export const TIMELINE_UNFOLLOW_EVENT = "timeline-unfollow";

interface FollowHandle {
  follow: TimelineFollow;
  programmaticTop: number | null;
}

const containerFollows = new WeakMap<HTMLElement, FollowHandle>();

export function isTimelineFollowing(container: HTMLElement): boolean {
  return containerFollows.get(container)?.follow.following ?? true;
}

export function adjustTimelineScroll(
  container: HTMLElement,
  nextTop: number,
  options?: { unfollow?: boolean },
): void {
  const handle = containerFollows.get(container);
  if (!handle) {
    if (options?.unfollow) container.dispatchEvent(new Event(TIMELINE_UNFOLLOW_EVENT));
    container.scrollTop = nextTop;
    return;
  }
  const before = container.scrollTop;
  handle.follow.adjust(container, nextTop, options);
  if (container.scrollTop !== before) {
    handle.programmaticTop = container.scrollTop;
  }
}

export function resetTimelineFollow(
  container: HTMLElement,
  options?: { scrollToBottom?: boolean },
): void {
  const handle = containerFollows.get(container);
  if (!handle) return;
  handle.programmaticTop = null;
  handle.follow.reset(container);
  if (options?.scrollToBottom) {
    queueMicrotask(() => {
      if (containerFollows.get(container) !== handle || !handle.follow.following) return;
      const before = container.scrollTop;
      container.scrollTop = container.scrollHeight;
      if (container.scrollTop !== before) handle.programmaticTop = container.scrollTop;
      handle.follow.sync(container);
    });
  }
}

export function followTimeline(
  container: HTMLElement,
  content: HTMLElement,
  options?: { onUserScroll?: (info: { top: number; movingUp: boolean }) => void },
): () => void {
  const follow = new TimelineFollow();
  follow.sync(container);
  const handle: FollowHandle = { follow, programmaticTop: null };
  containerFollows.set(container, handle);

  const onScroll = () => {
    const top = container.scrollTop;
    if (handle.programmaticTop !== null && Math.abs(top - handle.programmaticTop) <= 1) {
      handle.programmaticTop = null;
      follow.sync(container);
      return;
    }
    handle.programmaticTop = null;
    const prevTop = follow.trackedTop;
    follow.onScroll(container);
    options?.onUserScroll?.({ top: container.scrollTop, movingUp: container.scrollTop < prevTop });
  };
  container.addEventListener("scroll", onScroll, { passive: true });
  const unfollow = () => follow.release();
  container.addEventListener(TIMELINE_UNFOLLOW_EVENT, unfollow);
  const observer = new ResizeObserver(() => {
    const before = container.scrollTop;
    follow.onGrowth(container);
    if (container.scrollTop !== before) {
      handle.programmaticTop = container.scrollTop;
    }
  });
  observer.observe(content);
  observer.observe(container);
  return () => {
    observer.disconnect();
    container.removeEventListener("scroll", onScroll);
    container.removeEventListener(TIMELINE_UNFOLLOW_EVENT, unfollow);
    if (containerFollows.get(container) === handle) containerFollows.delete(container);
  };
}
