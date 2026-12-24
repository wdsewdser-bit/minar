/**
 * Windowed timeline: each item keeps a resident slot; far-off items collapse to a same-height placeholder and
 * render again when they come near. Only DOM-free decisions live here so node tests can cover them.
 */

/** Placeholder height before an item has ever been measured. */
export const SLOT_ESTIMATE_PX = 140;
/** The tail always renders: following and streaming happen there. */
export const SLOT_KEEP_TAIL = 6;
/** Items rendered right away when a session opens. */
export const SLOT_INITIAL_TAIL = 24;
/** Buffer above and below the viewport that counts as "near". */
export const SLOT_MARGIN_PX = 1600;

export const slotInitiallyMounted = (index: number, total: number) => index >= total - SLOT_INITIAL_TAIL;

/** Tail items and the running turn never unmount. */
export const slotPinned = (index: number, total: number, active: boolean) => active || index >= total - SLOT_KEEP_TAIL;

/**
 * Scroll correction after a slot changes height: only slots starting above the viewport top shift what the
 * user sees.
 */
export function slotScrollAdjust(slotTop: number, viewTop: number, oldHeight: number, newHeight: number): number {
  return slotTop < viewTop ? newHeight - oldHeight : 0;
}

export class SlotWindow {
  private heights = new Map<string, number>();
  private total = 0;
  private readonly estimate: number;
  constructor(estimate = SLOT_ESTIMATE_PX) {
    this.estimate = estimate;
  }

  /** Measured height, else the running average, else the estimate. */
  placeholder(id: string): number {
    const known = this.heights.get(id);
    if (known !== undefined) return known;
    return this.heights.size ? Math.round(this.total / this.heights.size) : this.estimate;
  }

  record(id: string, height: number) {
    if (!(height > 0)) return;
    this.total += height - (this.heights.get(id) ?? 0);
    this.heights.set(id, height);
  }

  /** Record the real height before unmounting; returns the placeholder height. */
  unmount(id: string, height: number): number {
    this.record(id, height);
    return this.placeholder(id);
  }

  /** Scroll correction once a placeholder has been replaced by content. */
  mount(id: string, height: number, slotTop: number, viewTop: number, beforeHeight?: number): number {
    const before = beforeHeight !== undefined && beforeHeight > 0 ? beforeHeight : this.placeholder(id);
    this.record(id, height);
    return slotScrollAdjust(slotTop, viewTop, before, height);
  }
}
