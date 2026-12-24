/**
 * 弹层（对话框、底部弹层）进浏览历史：每打开一层压一个历史条目，手机按返回键关掉最上面一层，而不是离开应用。
 * 界面里关掉的弹层，下一拍确认当前条目还是它自己才退一格；同一拍里先关后开（换成另一个弹层）时旧条目留作“孤儿”，
 * 之后退到孤儿条目上会自动再退一格。忙碌中的弹层不能被返回键关掉，就把它的条目补压回去。
 * Modal layers mirrored into history: one entry per open layer, so Back closes the top layer instead of leaving the app.
 * A layer closed from the UI goes back only if its entry is still current on the next tick; a close-then-open in one tick
 * leaves an orphan entry that is skipped when reached. A busy layer re-pushes its entry instead of closing.
 */

export const MODAL_STATE_KEY = "minarModal";

/** A step back that the browser has not finished after this time was dropped. */
const RETURN_MS = 1500;

export interface ModalHistoryPort {
  readonly state: unknown;
  pushState(data: unknown, unused: string): void;
  back(): void;
}

export interface ModalHistoryOptions {
  history: ModalHistoryPort;
  token: string;
  defer?: (fn: () => void) => void;
}

interface Layer {
  serial: number;
  close: () => void;
  busy?: () => boolean;
  popped: boolean;
}

/** 历史条目里的弹层序号；别的页面加载（令牌不同）或没有弹层时为 0 / Serial of the modal owning an entry, 0 if none or foreign. */
export function modalSerial(state: unknown, token?: string): number {
  if (!state || typeof state !== "object") return 0;
  const saved = (state as Record<string, unknown>)[MODAL_STATE_KEY] as
    | { token?: unknown; serial?: unknown }
    | undefined;
  return saved && (token === undefined || saved.token === token) && typeof saved.serial === "number" ? saved.serial : 0;
}

export function modalHistoryState(state: unknown, token: string, serial: number): Record<string, unknown> {
  // 保留其他键（右侧面板的导航栈），否则面板会以为自己的条目被改写 / Keep other keys such as the side-panel stack.
  const base = state && typeof state === "object" ? { ...(state as Record<string, unknown>) } : {};
  base[MODAL_STATE_KEY] = { token, serial };
  return base;
}

/** 去掉条目里的弹层标记（别的导航压新条目时用）/ Strip the modal marker before another navigator pushes an entry. */
export function withoutModalMarker(state: unknown): unknown {
  if (!state || typeof state !== "object" || !(MODAL_STATE_KEY in (state as Record<string, unknown>))) return state;
  const copy = { ...(state as Record<string, unknown>) };
  delete copy[MODAL_STATE_KEY];
  return copy;
}

export function createModalHistory(options: ModalHistoryOptions) {
  const defer =
    options.defer ??
    ((fn: () => void) => {
      setTimeout(fn, 0);
    });
  const layers: Layer[] = [];
  const closed = new Set<number>();
  let next = 0;
  let returning: { serial: number; until: number } | undefined;
  /** history.back() finishes later. Remember which layers existed, so its popstate cannot close one opened meanwhile. */
  const stepBack = () => {
    returning = { serial: next, until: Date.now() + RETURN_MS };
    options.history.back();
  };

  // Reload loses the layers, not their history entries. Walk back to the underlying page.
  const stale = (state: unknown) => modalSerial(state) !== 0 && !modalSerial(state, options.token);
  if (stale(options.history.state)) stepBack();

  const push = (serial: number) =>
    options.history.pushState(modalHistoryState(options.history.state, options.token, serial), "");

  return {
    /** 打开一层，返回释放函数（弹层卸载时调用）/ Open a layer; call the returned release when the layer unmounts. */
    open(close: () => void, busy?: () => boolean): () => void {
      const layer: Layer = { serial: ++next, close, busy, popped: false };
      push(layer.serial);
      layers.push(layer);
      return () => {
        const index = layers.indexOf(layer);
        if (index < 0) return;
        layers.splice(index, 1);
        closed.add(layer.serial);
        if (layer.popped) return;
        defer(() => {
          if (modalSerial(options.history.state, options.token) === layer.serial) stepBack();
        });
      };
    },
    popstate(state: unknown) {
      const serial = modalSerial(state, options.token);
      const newest = returning && Date.now() < returning.until ? returning.serial : next;
      returning = undefined;
      const opened = layers.filter((layer) => layer.serial > newest);
      if (opened.length) {
        for (const layer of opened) push(layer.serial);
        return;
      }
      // 退到这一格以上的弹层都要关，从最上面开始 / Close every layer above the entry we landed on, top first.
      for (let i = layers.length - 1; i >= 0; i--) {
        const layer = layers[i];
        if (layer.serial <= serial) break;
        if (layer.busy?.()) {
          push(layer.serial);
          return;
        }
        layer.popped = true;
        layer.close();
        // close() 通常会同步卸载并释放；没有释放的也从栈里拿掉 / Drop it even if close() did not release synchronously.
        const still = layers.indexOf(layer);
        if (still >= 0) {
          layers.splice(still, 1);
          closed.add(layer.serial);
        }
      }
      if (stale(state) || (serial && closed.has(serial))) stepBack();
    },
    depth: () => layers.length,
  };
}
