import { language, serverTexts } from "./translate.ts";

const CHINESE = /[\u4e00-\u9fff]/;

/** The texts of zh/server.ts that hold a value or follow another text. */
interface Template {
  /** Its first group is the text before, the others are the values. */
  pattern: RegExp;
  chinese: string;
}

const texts = new Map(Object.entries(serverTexts));
const VALUES: Record<string, string> = { "{}": "([^]*?)", "{n}": "(-?\\d+)" };

// The one that says most is tried first.
const templates: Template[] = [...texts]
  .filter(([english]) => /^[\s,;]|\{n?\}/.test(english))
  .sort(([a], [b]) => b.length - a.length)
  .map(([english, chinese]) => {
    const parts = english.split(/(\{n?\})/).map((part) => VALUES[part] ?? part.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
    const before = /^[\s,;]/.test(english) ? VALUES["{}"] : "()";
    return { pattern: new RegExp(`^${before}${parts.join("")}$`), chinese };
  });

function inChinese(text: string): string {
  const whole = texts.get(text);
  if (whole !== undefined || !text) return whole ?? text;
  for (const { pattern, chinese } of templates) {
    const found = pattern.exec(text);
    if (found)
      return inChinese(found[1]) + chinese.replace(/\{(\d)\}/g, (_, place) => inChinese(found[Number(place) + 1]));
  }
  // Several texts in one line.
  const parts = text.split("; ");
  if (parts.length === 1) return text;
  const translated = parts.map(inChinese);
  return translated.some((part, place) => part !== parts[place]) ? translated.join("；") : text;
}

/**
 * A text of the server in the language of the page. The server writes English. What it stored before version 1.0 is
 * Chinese or holds both languages: "没有可回退的内容 / Nothing to revert."
 */
export function serverText(text: string): string {
  // The separator may follow Chinese punctuation without a space. "供应商 / 账户" stays: its second half is Chinese.
  const english = /\s*\/\s(?=[A-Z])([^㐀-鿿＀-￯\n]*)$/u.exec(text);
  const halves =
    english && CHINESE.test(text.slice(0, english.index)) ? [english[1], text.slice(0, english.index)] : [];
  if (language === "zh") return inChinese((halves[1] ?? text).trimEnd());
  return (halves[0] ?? text).trimEnd();
}
