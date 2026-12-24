import { createSignal } from "solid-js";

/** 列表悬停与键盘上下键统一高亮状态：最后一次操作为准，鼠标移出回到键盘活动项 / Unified hover + keyboard active state for listboxes. */
export function listHighlight() {
  const [hovered, setHovered] = createSignal<string | null>(null);
  const [keyboard, setKeyboard] = createSignal<string | null>(null);
  const [lastInput, setLastInput] = createSignal<"mouse" | "keyboard" | null>(null);

  const active = (keys: readonly string[]): string | null => {
    const mode = lastInput();
    const h = hovered();
    const k = keyboard();
    if (mode === "mouse" && h !== null && keys.includes(h)) return h;
    if (k !== null && keys.includes(k)) return k;
    if (h !== null && keys.includes(h)) return h;
    return null;
  };

  return {
    active,
    lastInput,
    hover(key: string) {
      if (hovered() === key && lastInput() === "mouse") return;
      setHovered(key);
      setLastInput("mouse");
    },
    leave() {
      setHovered(null);
      if (keyboard() !== null) setLastInput("keyboard");
      else setLastInput(null);
    },
    move(keys: readonly string[], delta: 1 | -1): string | null {
      if (keys.length === 0) return null;
      const cur = active(keys);
      const idx = cur === null ? -1 : keys.indexOf(cur);
      const next = idx < 0 ? (delta > 0 ? 0 : keys.length - 1) : (idx + delta + keys.length) % keys.length;
      const key = keys[next] ?? null;
      setKeyboard(key);
      setLastInput("keyboard");
      return key;
    },
    reset() {
      setHovered(null);
      setKeyboard(null);
      setLastInput(null);
    },
  };
}
