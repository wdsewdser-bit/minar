/**
 * Reasoning summaries arrive as parts that usually start with a `**Title**` line. The backend appends the
 * parts with no separator, so the titles run together. We split them again at display time, conservatively:
 * only the `****` seam and a title glued after sentence-ending punctuation at the end of a line. Inline bold
 * inside a sentence is left alone.
 */

/** A heading or a run of body text. */
export type ThinkingBlock = { kind: "heading"; text: string } | { kind: "text"; text: string };

const SEAM = /\*\*\*\*(?=[^*\s])/g;
// Bold run glued right after sentence-ending punctuation, ending its line.
const GLUED_TITLE = /([.!?。！？:：)）])(\*\*[^*\n]{1,160}\*\*)(?=[ \t]*(?:\r?\n|$))/g;
const HEADING_LINE = /^\s*\*\*([^*\n]+?)\*\*\s*$/;

/** Re-separate glued summary parts; text without markers is returned unchanged. */
export function normalizeThinking(text: string): string {
  if (!text.includes("**")) return text;
  return text.replace(SEAM, "**\n\n**").replace(GLUED_TITLE, "$1\n\n$2");
}

/** Splits the text into headings and paragraphs; only a line that is wholly bold is a heading. */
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
 * Collapsed preview: while streaming, the latest title (or last line); once done, the first title or line.
 * Only the needed end of long reasoning is scanned. The row itself cuts what is wider than the page.
 */
export function thinkingPreview(text: string, live?: boolean, max = 240): string {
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
