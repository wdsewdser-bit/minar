import type { JSX } from "solid-js";
import { createEffect, createMemo, createSignal, For, Index, onCleanup, Show } from "solid-js";
import { copyText } from "./clipboard.ts";
import { fenceLanguage, highlight } from "./highlightCore.ts";

function safeLink(href: string): string | undefined {
  if (/[\u0000-\u0020\u007f]/.test(href)) return;
  return /^(https?:|mailto:)/i.test(href) || /^(#|\/|\.\.?\/)/.test(href) ? href : undefined;
}
// 一次扫描找出同行下一个等长反引号串；流式文本末尾未闭合也只扫描一次。
// Match whole backtick runs by width without backtracking over an unfinished stream.
function codeClosers(text: string) {
  const last = new Map<number, number>(),
    next = new Map<number, number>();
  for (const run of text.matchAll(/\x60+|\n/g)) {
    if (run[0] === "\n") {
      last.clear();
      continue;
    }
    const width = run[0].length,
      prev = last.get(width);
    if (prev !== undefined) next.set(prev, run.index);
    last.set(width, run.index);
  }
  return next;
}
function inline(text: string, depth = 0): JSX.Element {
  if (depth > 8) return text;
  // 链接地址允许一层成对括号（如维基百科词条）/ Link URLs may hold one level of balanced parentheses (e.g. Wikipedia titles).
  // 行内代码两端反引号个数相同，"```npm i```" 也是行内代码 / A code span closes with a backtick run as long as its opener, so "```npm i```" is inline code too.
  const pieces: JSX.Element[] = [];
  const pattern = /\x60+|\*\*[^*\n]+\*\*|\[[^\]\n]+\]\((?:[^\s()]|\([^\s()]*\))+\)/g;
  let at = 0;
  const closes = text.includes("\x60") ? codeClosers(text) : undefined;
  for (let match = pattern.exec(text); match; match = pattern.exec(text)) {
    const n = match.index,
      token = match[0];
    if (token.startsWith("\x60")) {
      const close = closes?.get(n);
      if (close === undefined) continue;
      pieces.push(text.slice(at, n), <code>{text.slice(n + token.length, close)}</code>);
      at = pattern.lastIndex = close + token.length;
      continue;
    }
    pieces.push(text.slice(at, n));
    if (token.startsWith("**")) pieces.push(<strong>{inline(token.slice(2, -2), depth + 1)}</strong>);
    else {
      const split = token.indexOf("](");
      const label = token.slice(1, split),
        url = safeLink(token.slice(split + 2, -1));
      pieces.push(
        url ? (
          <a href={url} target="_blank" rel="noopener noreferrer">
            {inline(label, depth + 1)}
          </a>
        ) : (
          token
        ),
      );
    }
    at = n + token.length;
  }
  pieces.push(text.slice(at));
  return pieces;
}
type Block = {
  kind: "code" | "paragraph" | "ul" | "ol" | "heading" | "hr" | "quote" | "table";
  text?: string;
  lang?: string;
  items?: string[];
  depths?: number[];
  orders?: boolean[];
  start?: number;
  level?: number;
  head?: string[];
  rows?: string[][];
  align?: ("center" | "right" | undefined)[];
};
const HEADING = /^ {0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$/,
  RULE = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/,
  QUOTE = /^ {0,3}>\s?/,
  FENCE = /^\s*(\x60{3,})([^\x60]*)$/,
  LIST = /^(\s*)(?:([-+*])|([0-9]+)[.)])\s+(.+)$/;
// 行内代码里的竖线和转义竖线不分列 / Pipes inside code spans or escaped pipes do not split cells.
const cells = (line: string) => {
  const parts = line.trim().match(/(?:\\\||\x60[^\x60]*\x60|[^|])+|\|/g) ?? [];
  const out: string[] = [""];
  for (const p of parts) {
    if (p === "|") out.push("");
    else out[out.length - 1] += p;
  }
  const t = line.trim();
  if (t.startsWith("|")) out.shift();
  if (t.endsWith("|") && !t.endsWith("\\|")) out.pop();
  return out.map((c) => c.trim().replace(/\\\|/g, "|"));
};
const isRule = (line: string) =>
  line.includes("|") && cells(line).length > 0 && cells(line).every((c) => /^:?-+:?$/.test(c));
const isTable = (lines: string[], n: number) =>
  lines[n].includes("|") &&
  n + 1 < lines.length &&
  isRule(lines[n + 1]) &&
  cells(lines[n]).length === cells(lines[n + 1]).length;
function blocks(source: string, starts?: number[]): Block[] {
  const lines = source.replace(/\r\n?/g, "\n").split("\n"),
    out: Block[] = [];
  let n = 0;
  while (n < lines.length) {
    if (!lines[n].trim()) {
      n++;
      continue;
    }
    starts?.push(n);
    const fence = lines[n].match(FENCE);
    // 信息串里有反引号的行是行内代码而非围栏 / A line whose info string contains a backtick is inline code, not a fence.
    // 闭围栏只含反引号，且不短于开围栏：四个反引号里可以放三个反引号的示例 / A closing fence is bare and at least as long as its opener.
    if (fence) {
      const size = fence[1].length,
        lang = fenceLanguage(fence[2]);
      n++;
      const code: string[] = [];
      while (n < lines.length) {
        const close = lines[n].match(/^\s*(\x60{3,})\s*$/);
        if (close && close[1].length >= size) break;
        code.push(lines[n++]);
      }
      if (n < lines.length) n++;
      out.push({ kind: "code", text: code.join("\n"), lang });
      continue;
    }
    const heading = lines[n].match(HEADING);
    if (heading) {
      out.push({ kind: "heading", level: heading[1].length, text: heading[2] });
      n++;
      continue;
    }
    if (RULE.test(lines[n])) {
      out.push({ kind: "hr" });
      n++;
      continue;
    }
    if (QUOTE.test(lines[n])) {
      const quote: string[] = [];
      while (n < lines.length && QUOTE.test(lines[n])) quote.push(lines[n++].replace(QUOTE, ""));
      out.push({ kind: "quote", text: quote.join("\n") });
      continue;
    }
    if (isTable(lines, n)) {
      const head = cells(lines[n]),
        align = cells(lines[n + 1]).map((c) =>
          c.endsWith(":") ? (c.startsWith(":") ? "center" : "right") : undefined,
        ),
        rows: string[][] = [];
      n += 2;
      while (n < lines.length && lines[n].trim() && lines[n].includes("|")) {
        const row = cells(lines[n++]);
        rows.push(head.map((_, i) => row[i] ?? ""));
      }
      out.push({ kind: "table", head, align, rows });
      continue;
    }
    const list = lines[n].match(LIST);
    if (list) {
      // 条目保持扁平字符串（流式复用按 === 比较），层级另存在 depths；只有顶层类型变了才断开列表。
      // Items stay flat strings (stream reuse compares with ===) and nesting lives in depths; only a top-level type change ends the list.
      // 有序列表记下首项编号，被代码块等打断后从原编号接着显示 / An ordered list keeps its first number, so a list resumed after a code block shows the right step.
      const ordered = !!list[3],
        start = ordered ? Number(list[3]) : undefined,
        items: string[] = [],
        depths: number[] = [],
        orders: boolean[] = [];
      let stack: number[] = [];
      while (n < lines.length) {
        // 空行后若是嵌套条目或同类顶层条目，仍属同一个（松散）列表 / After blank lines, a nested item or a same-type top-level item continues the (loose) list.
        if (!lines[n].trim()) {
          n++;
          continue;
        }
        // 分隔线和表格优先级高于列表 / Keep block precedence even between list items.
        const m = lines[n].match(LIST);
        if (!m || RULE.test(lines[n]) || isTable(lines, n)) break;
        const indent = m[1].replace(/\t/g, "    ").length,
          next = stack.slice();
        while (next.length > 1 && indent < next[next.length - 1]) next.pop();
        if (!next.length || indent >= next[next.length - 1] + 2) next.push(indent);
        else if (next.length === 1) next[0] = Math.min(next[0], indent);
        const depth = next.length - 1;
        if (depth === 0 && !!m[3] !== ordered) break;
        stack = next;
        items.push(m[4]);
        depths.push(depth);
        orders.push(!!m[3]);
        n++;
      }
      const block: Block = depths.some((d) => d > 0)
        ? { kind: ordered ? "ol" : "ul", items, depths, orders }
        : { kind: ordered ? "ol" : "ul", items };
      if (start !== undefined && start !== 1) block.start = start;
      out.push(block);
      continue;
    }
    const paragraph: string[] = [lines[n++]];
    while (
      n < lines.length &&
      lines[n].trim() &&
      !/^\s*(\x60{3,}[^\x60]*$|[-+*]\s|[0-9]+[.)]\s)/.test(lines[n]) &&
      !HEADING.test(lines[n]) &&
      !RULE.test(lines[n]) &&
      !QUOTE.test(lines[n]) &&
      !isTable(lines, n)
    )
      paragraph.push(lines[n++]);
    out.push({ kind: "paragraph", text: paragraph.join("\n") });
  }
  return out;
}
function Table(props: { block: Block }) {
  const style = (i: number): JSX.CSSProperties | undefined =>
    props.block.align?.[i] ? { "text-align": props.block.align[i] } : undefined;
  return (
    <div class="md-table">
      <table>
        <thead>
          <tr>
            <For each={props.block.head}>{(c, i) => <th style={style(i())}>{inline(c)}</th>}</For>
          </tr>
        </thead>
        <tbody>
          <For each={props.block.rows}>
            {(row) => (
              <tr>
                <For each={row}>{(c, i) => <td style={style(i())}>{inline(c)}</td>}</For>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}
/**
 * 代码块：顶栏是语言名和复制按钮，正文按语言着色。着色片段只作为文本节点插入。
 * A code block: a bar with the language and a copy button, then the coloured source. Coloured
 * pieces are inserted as text nodes only.
 */
function CodeBlock(props: { block: Block; streaming?: boolean }) {
  const [copied, setCopied] = createSignal<"" | "ok" | "failed">("");
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));
  const copy = async () => {
    const ok = await copyText(props.block.text ?? "");
    setCopied(ok ? "ok" : "failed");
    clearTimeout(timer);
    timer = setTimeout(() => setCopied(""), 1600);
  };
  // 流式输出时最多每 100ms 重新着色一次；新到的文字先按原色接在后面，已着色的部分不重建。
  // While streaming, recolour at most every 100ms: new text follows uncoloured and the coloured part is not rebuilt.
  const source = () => props.block.text ?? "";
  const lang = createMemo(() => props.block.lang);
  const [settled, setSettled] = createSignal(source());
  let hlTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(hlTimer));
  createEffect(() => {
    const text = source();
    if (props.streaming) {
      hlTimer ??= setTimeout(() => {
        hlTimer = undefined;
        setSettled(source());
      }, 100);
      return;
    }
    clearTimeout(hlTimer);
    hlTimer = undefined;
    setSettled(text);
  });
  const coloured = createMemo(() => (source().startsWith(settled()) ? settled() : ""));
  const tokens = createMemo(() => highlight(coloured(), lang()));
  return (
    <div class="md-code">
      <div class="md-code-head">
        <span class="md-code-lang">{props.block.lang || "代码"}</span>
        <button type="button" class="md-code-copy" aria-live="polite" onClick={() => void copy()}>
          {copied() === "ok" ? "已复制" : copied() === "failed" ? "复制失败" : "复制"}
        </button>
      </div>
      <pre>
        <code>
          {tokens().map((token) => (token.kind ? <span class={`tk-${token.kind}`}>{token.text}</span> : token.text))}
          {source().slice(coloured().length)}
        </code>
      </pre>
    </div>
  );
}
type ListNode = { text: string; ordered: boolean; children: ListNode[] };
/** 把扁平条目按 depths 还原成树；depths 每次最多加深一层 / Rebuild the tree from flat items; depths deepen one level at a time. */
function listTree(block: Block): ListNode[] {
  const root: ListNode[] = [],
    levels: ListNode[][] = [root];
  (block.items ?? []).forEach((text, i) => {
    const depth = Math.min(block.depths?.[i] ?? 0, levels.length - 1),
      node: ListNode = { text, ordered: block.orders?.[i] ?? false, children: [] };
    levels.length = depth + 1;
    levels[depth].push(node);
    levels.push(node.children);
  });
  return root;
}
function nestedList(nodes: ListNode[], ordered: boolean, start?: number): JSX.Element {
  const body = () => (
    <For each={nodes}>
      {(node) => (
        <li>
          {inline(node.text)}
          {node.children.length ? nestedList(node.children, node.children[0].ordered) : null}
        </li>
      )}
    </For>
  );
  return ordered ? <ol start={start}>{body()}</ol> : <ul>{body()}</ul>;
}
function render(block: Block): JSX.Element {
  switch (block.kind) {
    case "ul":
      return block.depths ? (
        nestedList(listTree(block), false)
      ) : (
        <ul>
          <For each={block.items}>{(item) => <li>{inline(item)}</li>}</For>
        </ul>
      );
    case "ol":
      return block.depths ? (
        nestedList(listTree(block), true, block.start)
      ) : (
        <ol start={block.start}>
          <For each={block.items}>{(item) => <li>{inline(item)}</li>}</For>
        </ol>
      );
    case "heading":
      return (
        <div class={`md-h md-h${block.level}`} role="heading" aria-level={block.level}>
          {inline(block.text ?? "")}
        </div>
      );
    case "hr":
      return <hr />;
    case "quote":
      return (
        <blockquote>
          <Markdown text={block.text ?? ""} />
        </blockquote>
      );
    case "table":
      return <Table block={block} />;
    default:
      return <p>{inline(block.text ?? "")}</p>;
  }
}
const sameList = (a?: readonly unknown[], b?: readonly unknown[]) =>
  a === b || (!!a && !!b && a.length === b.length && a.every((v, i) => v === b[i]));
const sameBlock = (a: Block, b: Block) =>
  a.kind === b.kind &&
  a.text === b.text &&
  a.lang === b.lang &&
  a.level === b.level &&
  a.start === b.start &&
  sameList(a.items, b.items) &&
  sameList(a.depths, b.depths) &&
  sameList(a.orders, b.orders) &&
  sameList(a.head, b.head) &&
  sameList(a.align, b.align) &&
  (a.rows === b.rows ||
    (!!a.rows && !!b.rows && a.rows.length === b.rows.length && a.rows.every((row, i) => sameList(row, b.rows![i]))));
/**
 * 同一位置内容没变的块沿用上一次的对象，<For> 就保留它的节点；流式追加时只重建变化的尾块。
 * 按位置比对而不按内容查表：两段相同的文字不能拿到同一个对象。
 * Keep the previous object for a block whose content at that position is unchanged, so <For>
 * keeps its DOM node and a streamed append rebuilds only the changed tail. Matching is by
 * position, never by content lookup: two identical paragraphs must stay two objects.
 */
export function reuseBlocks(previous: readonly Block[], next: Block[]): Block[] {
  return next.map((block, i) => (previous[i] && sameBlock(previous[i], block) ? previous[i] : block));
}
export const parseBlocks = (text: string) => blocks(text);

export function createBlockParser() {
  let previous: Block[] = [],
    lastText = "";
  let keep = 0,
    offset = 0;
  return (text: string) => {
    if (text === lastText) return previous;
    // A replacement can remove a block boundary even when the prefix is intact.
    if (!text.startsWith(lastText)) {
      keep = 0;
      offset = 0;
    }
    lastText = text;
    const starts: number[] = [];
    const tail = text.slice(offset);
    const parsed = blocks(tail, starts);
    previous = previous.slice(0, keep).concat(reuseBlocks(previous.slice(keep), parsed));
    // A partial table rule can absorb the previous paragraph. Revisit both blocks.
    if (starts.length > 2) {
      const lines = starts[starts.length - 2];
      const breaks = /\r\n?|\n/g;
      for (let i = 0; i < lines; i++) breaks.exec(tail);
      offset += breaks.lastIndex;
      keep += starts.length - 2;
    }
    return previous;
  };
}
/** Raw HTML is always a text node; never use innerHTML for model/user output. */
export function Markdown(props: { text: string; streaming?: boolean }) {
  const parse = createBlockParser();
  const list = createMemo(() => parse(props.text));
  // 每块只跟踪自己的内容；在这里直接读 list() 会让每个增量重建全部块。
  // Each block tracks only its own content; reading list() here would rebuild every block on each delta.
  return (
    <div class="markdown-body">
      <Index each={list()}>
        {(block, idx) => (
          <Show when={block().kind === "code"} fallback={render(block())}>
            <CodeBlock block={block()} streaming={props.streaming && idx === list().length - 1} />
          </Show>
        )}
      </Index>
    </div>
  );
}
