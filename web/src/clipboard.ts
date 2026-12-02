/**
 * 复制文本。手机经局域网用 http 打开时没有 navigator.clipboard（非安全上下文），
 * 退回到选中临时文本框再执行 copy。返回是否成功。
 * Copy text. Over plain http on a LAN there is no navigator.clipboard (not a secure context),
 * so fall back to selecting a temporary textarea. Resolves to whether the copy worked.
 */
export async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // 权限被拒时仍试一次回退 / Still try the fallback when permission is denied.
  }
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.cssText = "position:fixed;top:0;left:0;width:1px;height:1px;opacity:0;";
    document.body.appendChild(area);
    const active = document.activeElement as HTMLElement | null;
    area.select();
    area.setSelectionRange(0, text.length);
    const ok = document.execCommand("copy");
    area.remove();
    active?.focus?.();
    return ok;
  } catch {
    return false;
  }
}
