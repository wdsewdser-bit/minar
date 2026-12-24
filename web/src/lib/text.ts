/** Server texts can still end with an English half ("没有可回退的内容 / Nothing to revert."): this removes it. */
export function zhOnly(text: string): string {
  // The separator may follow Chinese punctuation without a space. "供应商 / 账户" stays: its second half is Chinese.
  return text.replace(/\s*\/\s(?=[A-Z])[^㐀-鿿＀-￯]*$/u, "").trimEnd();
}

/** Why a provider cannot be used. A reason that exists only in English gets a Chinese summary by its keywords. */
export function zhReason(text: string | null | undefined, available?: boolean): string {
  const t = zhOnly(text ?? "");
  if (!t || /[\u4e00-\u9fff]/.test(t)) return t;
  if (/login required|not logged in|sign in/i.test(t)) return "需要先登录，登录后重新检测";
  if (/key|credential|unauthori[sz]ed|401|403/i.test(t)) return "缺少或无效的密钥，请检查环境变量后重新检测";
  if (/timeout|timed out/i.test(t)) return "检测超时，请稍后重新检测";
  if (/unreachable|connect|refused|network/i.test(t)) return "无法连通，请检查地址和网络后重新检测";
  return available ? "可用" : "不可用，请重新检测";
}

export function asStr(v: unknown): string | undefined {
  return typeof v === "string" && v.length > 0 ? v : undefined;
}
