/** 模态对话框 Tab 焦点圈定：到达首尾边界或焦点在框外时回绕到另一端 / Focus trap boundary helper for modal dialogs. */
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
