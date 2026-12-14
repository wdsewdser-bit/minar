export interface ScrollView { scrollTop: number; scrollHeight: number; clientHeight: number; }

/** Keep the pre-growth follow intent, never infer it from the new height. */
export class TimelineFollow {
  following = true;
  private lastTop = 0;
  private lastBottom = 0;

  onScroll(view: ScrollView) {
    const top = view.scrollTop;
    const bottom = view.scrollHeight - view.clientHeight;
    // The user may reach the previous bottom just before a new part grows
    // the DOM. Only downward motion qualifies as a return to that bottom.
    if (bottom - top <= 48 || (top > this.lastTop && this.lastBottom - top <= 48)) this.following = true;
    else if (top < this.lastTop) this.following = false;
    this.lastTop = top;
  }

  /** A programmatic jump: stop following and forget the stale bottom so the jump is not read as a return to it. */
  release() {
    this.following = false;
    this.lastBottom = Number.POSITIVE_INFINITY;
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

export function followTimeline(container: HTMLElement, content: HTMLElement): () => void {
  const follow = new TimelineFollow();
  const onScroll = () => follow.onScroll(container);
  container.addEventListener("scroll", onScroll, { passive: true });
  const unfollow = () => follow.release();
  container.addEventListener(TIMELINE_UNFOLLOW_EVENT, unfollow);
  const observer = new ResizeObserver(() => follow.onGrowth(container));
  observer.observe(content);
  observer.observe(container);
  return () => {
    observer.disconnect();
    container.removeEventListener("scroll", onScroll);
    container.removeEventListener(TIMELINE_UNFOLLOW_EVENT, unfollow);
  };
}
