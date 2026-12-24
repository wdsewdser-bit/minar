/** Keeps Tab inside a modal dialog: past either end, or from outside, the focus goes on at the other end. */
export function trapFocusTarget<T>(focusables: readonly T[], active: T | null, shiftKey: boolean): T | undefined {
  if (focusables.length === 0) return undefined;
  const idx = active ? focusables.indexOf(active) : -1;
  if (shiftKey) {
    if (idx <= 0) return focusables[focusables.length - 1];
    return undefined;
  }
  if (idx < 0 || idx === focusables.length - 1) return focusables[0];
  return undefined;
}
