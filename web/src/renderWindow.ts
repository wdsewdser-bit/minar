/**
 * 长会话窗口化渲染：每条时间线项一个常驻的槽位，离屏幕远的只留一个等高的占位，靠近时再渲染。
 * 这里只放与 DOM 无关的决策，便于 node 测试；观察和测量在 Messages.tsx 的 WindowSlot 里。
 * Windowed timeline: each item keeps a resident slot; far-off items collapse to a same-height placeholder and render again
 * when they come near. Only DOM-free decisions live here so node tests can cover them.
 */

/** 从没量过高度时的占位估计 / Placeholder height before an item has ever been measured. */
export const SLOT_ESTIMATE_PX = 140;
/** 末尾这几项总是渲染：跟随滚动、流式输出都在这里 / The tail always renders: following and streaming happen there. */
export const SLOT_KEEP_TAIL = 6;
/** 首次打开会话时直接渲染的末尾项数 / Items rendered right away when a session opens. */
export const SLOT_INITIAL_TAIL = 24;
/** 视口上下各留多少像素的缓冲区，进入就渲染 / Buffer above and below the viewport that counts as "near". */
export const SLOT_MARGIN_PX = 1600;

export const slotInitiallyMounted = (index: number, total: number) => index >= total - SLOT_INITIAL_TAIL;

/** 末尾项和正在运行的回合不卸载 / Tail items and the running turn never unmount. */
export const slotPinned = (index: number, total: number, active: boolean) => active || index >= total - SLOT_KEEP_TAIL;

/**
 * 槽位高度变化后要补的滚动量：槽位起点在视口上沿之上时，补上高度差，屏幕上的内容才不跳；在视口里或下面不补。
 * Scroll correction after a slot changes height: only slots starting above the viewport top shift what the user sees.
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

  /** 占位高度：量过就用实测值，否则用已量项的平均值 / Measured height, else the running average, else the estimate. */
  placeholder(id: string): number {
    const known = this.heights.get(id);
    if (known !== undefined) return known;
    return this.heights.size ? Math.round(this.total / this.heights.size) : this.estimate;
  }

  measured(id: string): boolean {
    return this.heights.has(id);
  }

  record(id: string, height: number) {
    if (!(height > 0)) return;
    this.total += height - (this.heights.get(id) ?? 0);
    this.heights.set(id, height);
  }

  /** 卸载前记下真实高度，返回占位高度 / Record the real height before unmounting; returns the placeholder height. */
  unmount(id: string, height: number): number {
    this.record(id, height);
    return this.placeholder(id);
  }

  /** 渲染后的实际高度与占位比较，得到滚动补偿 / Scroll correction once a placeholder has been replaced by content. */
  mount(id: string, height: number, slotTop: number, viewTop: number, beforeHeight?: number): number {
    const before = beforeHeight !== undefined && beforeHeight > 0 ? beforeHeight : this.placeholder(id);
    this.record(id, height);
    return slotScrollAdjust(slotTop, viewTop, before, height);
  }

  forget(id: string) {
    const h = this.heights.get(id);
    if (h === undefined) return;
    this.total -= h;
    this.heights.delete(id);
  }
}
