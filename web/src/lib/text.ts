import { language, t } from "../i18n/translate.ts";

const CHINESE = /[\u4e00-\u9fff]/;

/** Some texts of the server hold both languages ("没有可回退的内容 / Nothing to revert."): this leaves the one of the page. */
export function oneLanguage(text: string): string {
  // The separator may follow Chinese punctuation without a space. "供应商 / 账户" stays: its second half is Chinese.
  const english = /\s*\/\s(?=[A-Z])([^㐀-鿿＀-￯]*)$/u.exec(text);
  if (!english || !CHINESE.test(text.slice(0, english.index))) return text.trimEnd();
  return (language === "zh" ? text.slice(0, english.index) : english[1]).trimEnd();
}

/** Why a provider cannot be used. The Chinese page sums up a reason that exists only in English, by its keywords. */
export function providerReason(text: string | null | undefined, available?: boolean): string {
  const reason = oneLanguage(text ?? "");
  if (!reason || language !== "zh" || CHINESE.test(reason)) return reason;
  if (/login required|not logged in|sign in/i.test(reason)) return t("Log in first, then check again");
  if (/key|credential|unauthori[sz]ed|401|403/i.test(reason))
    return t("The key is missing or not valid. Check the environment variable, then check again");
  if (/timeout|timed out/i.test(reason)) return t("The check took too long. Check again in a moment");
  if (/unreachable|connect|refused|network/i.test(reason))
    return t("It cannot be reached. Check the address and the network, then check again");
  return available ? t("Available") : t("Not available. Check again");
}

export function asStr(v: unknown): string | undefined {
  return typeof v === "string" && v.length > 0 ? v : undefined;
}
