import { createSignal } from "solid-js";

/**
 * One highlight for the pointer and the arrow keys: the last action wins, and when the pointer leaves it
 * returns to the item of the keyboard.
 */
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
