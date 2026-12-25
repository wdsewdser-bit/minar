const APPLE = typeof navigator !== "undefined" && /^(Mac|iPhone|iPad)/.test(navigator.platform);

/** A shortcut as the keys of this device show it: "Ctrl+Shift+O", and "⇧⌘O" on Apple keyboards. */
export function shortcut(keys: string, apple = APPLE): string {
  if (!apple) return keys;
  const names = keys.split("+");
  const shift = names.includes("Shift") ? "⇧" : "";
  return shift + "⌘" + names.at(-1);
}
