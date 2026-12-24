/**
 * 思考摘要文本规整 / Normalizing reasoning-summary text.
 *
 * OpenAI Responses 的推理摘要按段（summary part）推送，每段通常以独占一行的 `**标题**` 开头。
 * 后端把各段的 delta 直接首尾相连，段与段之间没有分隔，于是界面上出现
 * `**正在检查工作区****我先检查工作区****Removing key**`。这里在显示边界把段重新拆开：
 * 只拆 `**A****B**` 这种接缝，以及紧跟在句末标点后、独占行尾的 `**标题**`；句中粗体不动。
 *
 * Reasoning summaries arrive as parts that usually start with a `**Title**` line. The backend
 * appends the parts with no separator, so the titles run together. We split them again at
 * display time, conservatively: only the `****` seam and a title glued after sentence-ending
 * punctuation at the end of a line. Inline bold inside a sentence is left alone.
 */

/** 一段标题或一段正文 / A heading or a run of body text. */
export type ThinkingBlock = { kind: "heading"; text: string } | { kind: "text"; text: string };

const SEAM = /\*\*\*\*(?=[^*\s])/g;
// 句末标点后紧贴一个独占行尾的粗体 / Bold run glued right after sentence-ending punctuation, ending its line.
const GLUED_TITLE = /([.!?。！？:：)）])(\*\*[^*\n]{1,160}\*\*)(?=[ \t]*(?:\r?\n|$))/g;
const HEADING_LINE = /^\s*\*\*([^*\n]+?)\*\*\s*$/;

/** 把粘连的摘要段拆成独立的段落；不含标记的文本原样返回 / Re-separate glued summary parts; text without markers is returned unchanged. */
export function normalizeThinking(text: string): string {
  if (!text.includes("**")) return text;
  return text.replace(SEAM, "**\n\n**").replace(GLUED_TITLE, "$1\n\n$2");
}

/** 规整后切成标题与正文块；独占一行的 `**…**` 才算标题 / Split into headings and text; only a line that is wholly `**…**` is a heading. */
export function thinkingBlocks(text: string): ThinkingBlock[] {
  const blocks: ThinkingBlock[] = [];
  let buffer: string[] = [];
  const flush = () => {
    const body = buffer
      .join("\n")
      .replace(/^\s*\n/, "")
      .replace(/\s+$/, "");
    if (body) blocks.push({ kind: "text", text: body });
    buffer = [];
  };
  for (const line of normalizeThinking(text).split("\n")) {
    const heading = HEADING_LINE.exec(line);
    if (heading) {
      flush();
      blocks.push({ kind: "heading", text: heading[1].trim() });
    } else buffer.push(line);
  }
  flush();
  return blocks;
}

const clip = (line: string, max: number) => (line.length > max ? line.slice(0, max) + "…" : line);
const unbold = (line: string) =>
  line
    .replace(/\*\*([^*\n]+?)\*\*/g, "$1")
    .replace(/^\*\*(?=\S)/, "")
    .trim();

/**
 * 折叠摘要：流式时取最新一段的标题（没有标题就取最后一行），完成后取第一段标题或首行。
 * 只扫描需要的一端，长思考不整段切分。
 * Collapsed preview: while streaming, the latest title (or last line); once done, the first title or line.
 * Only the needed end of long reasoning is scanned.
 */
export function thinkingPreview(text: string, live?: boolean, max = 80): string {
  if (live) {
    const tail = normalizeThinking(text.trimEnd().slice(-4000));
    const lines = tail
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean);
    for (let i = lines.length - 1; i >= 0; i--) {
      const heading = HEADING_LINE.exec(lines[i]);
      if (heading) return clip(heading[1].trim(), max);
    }
    return clip(unbold(lines.at(-1) ?? ""), max);
  }
  const head = normalizeThinking(text.slice(0, 4000));
  const line = /\S[^\r\n]*/.exec(head)?.[0].trim() ?? "";
  const heading = HEADING_LINE.exec(line);
  return clip(heading ? heading[1].trim() : unbold(line), max);
}
