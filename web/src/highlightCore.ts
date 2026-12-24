/**
 * 代码块的轻量着色：不引依赖，只分关键字、字符串、注释、数字，以及差异的增删行。
 * 不认识的语言原样返回。所有片段拼回去必须等于原文，渲染时只作为文本节点。
 * A small dependency-free colouring for code blocks: keywords, strings, comments, numbers and
 * diff lines. Unknown languages come back untouched. The pieces always join back into the
 * source, and they are only ever rendered as text nodes.
 */
export type TokenKind = "kw" | "str" | "com" | "num" | "add" | "del" | "meta";
export type Token = { kind?: TokenKind; text: string };

/** 超过这个长度不着色：流式输出时尾块每次追加都会重算 / Longer blocks stay plain; a streamed tail block is recomputed on every append. */
export const MAX_HIGHLIGHT_CHARS = 60_000;

type Grammar = {
  /** 行注释的起始符 / Line comment starters. */
  line?: string[];
  /** 行注释只在行首或空白之后才算（shell 的 $#、URL 里的 #）/ A line comment only counts at line start or after whitespace. */
  commentNeedsSpace?: boolean;
  block?: [string, string][];
  /** 能开启字符串的引号 / Characters that open a string. */
  quotes?: string;
  /** 允许跨行的引号 / Quotes whose strings may span lines. */
  multiline?: string;
  /** Python 的三引号 / Python triple quotes. */
  triple?: boolean;
  /** 单引号只是字符字面量（Rust 的生命周期 'a 不是字符串）/ A single quote is only a char literal (a Rust lifetime is not a string). */
  charLiteral?: boolean;
  keywords?: Set<string>;
  ignoreCase?: boolean;
  /** JSON：后面跟冒号的字符串是键 / JSON: a string followed by a colon is a key. */
  keyStrings?: boolean;
};

const words = (list: string) => new Set(list.split(" "));
const C_COMMENTS = { line: ["//"], block: [["/*", "*/"]] as [string, string][] };

const JS: Grammar = {
  ...C_COMMENTS,
  quotes: "\"'`",
  multiline: "`",
  keywords: words(
    "abstract as async await break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in instanceof interface keyof let namespace new null of private protected public readonly return satisfies set static super switch this throw true try type typeof undefined var void while yield",
  ),
};
const PYTHON: Grammar = {
  line: ["#"],
  quotes: "\"'",
  triple: true,
  keywords: words(
    "False None True and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return self try while with yield",
  ),
};
const RUST: Grammar = {
  ...C_COMMENTS,
  quotes: "\"'",
  multiline: '"',
  charLiteral: true,
  keywords: words(
    "Self as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self static struct super trait true type unsafe use where while",
  ),
};
const GO: Grammar = {
  ...C_COMMENTS,
  quotes: "\"'`",
  multiline: "`",
  charLiteral: true,
  keywords: words(
    "break case chan const continue default defer else fallthrough false for func go goto if import interface map nil package range return select struct switch true type var",
  ),
};
const C_WORDS = words(
  "abstract auto bool boolean break case catch char class const continue default delete do double else enum extends extern false final finally float for fun func if implements import in inline int interface internal let long namespace new nil null nullptr operator override package private protected public return short signed sizeof static struct super switch template this throw throws true try typedef typename union unsigned using val var virtual void volatile when while",
);
const C_FAMILY: Grammar = { ...C_COMMENTS, quotes: "\"'", charLiteral: true, keywords: C_WORDS };
const C_STRINGS: Grammar = { ...C_COMMENTS, quotes: "\"'", keywords: C_WORDS };
const SHELL: Grammar = {
  line: ["#"],
  commentNeedsSpace: true,
  quotes: "\"'",
  multiline: "\"'",
  keywords: words(
    "case do done elif else esac exit export fi for function if in local readonly return set then unset until while",
  ),
};
const POWERSHELL: Grammar = {
  line: ["#"],
  block: [["<#", "#>"]],
  commentNeedsSpace: true,
  quotes: "\"'",
  ignoreCase: true,
  keywords: words(
    "begin break catch class continue do else elseif end exit filter finally for foreach function if in param process return switch throw trap try until using while",
  ),
};
const SQL: Grammar = {
  line: ["--"],
  block: [["/*", "*/"]],
  quotes: "'\"",
  multiline: "'",
  ignoreCase: true,
  keywords: words(
    "add all alter and as asc begin between by case check column commit constraint create cross default delete desc distinct drop else end exists explain foreign from full group having if in index inner insert into is join key left like limit not null offset on or order outer pragma primary references right rollback select set table then transaction union unique update values view when where with",
  ),
};
const JSON_LIKE: Grammar = { ...C_COMMENTS, quotes: '"', keyStrings: true, keywords: words("false null true") };
const YAML: Grammar = {
  line: ["#"],
  commentNeedsSpace: true,
  quotes: "\"'",
  keywords: words("false no null off on true yes"),
};
const TOML: Grammar = {
  line: ["#"],
  commentNeedsSpace: true,
  quotes: "\"'",
  triple: true,
  keywords: words("false true"),
};
const INI: Grammar = { line: ["#", ";"], commentNeedsSpace: true, quotes: "\"'" };
const CSS: Grammar = { block: [["/*", "*/"]], quotes: "\"'" };
const DOCKERFILE: Grammar = {
  line: ["#"],
  commentNeedsSpace: true,
  quotes: "\"'",
  keywords: words(
    "ADD ARG AS CMD COPY ENTRYPOINT ENV EXPOSE FROM HEALTHCHECK LABEL ONBUILD RUN SHELL STOPSIGNAL USER VOLUME WORKDIR",
  ),
};
const RUBY: Grammar = {
  line: ["#"],
  quotes: "\"'",
  keywords: words(
    "alias and begin break case class def do else elsif end ensure false for if in module next nil not or redo require rescue retry return self super then true undef unless until when while yield",
  ),
};
const LUA: Grammar = {
  line: ["--"],
  block: [["--[[", "]]"]],
  quotes: "\"'",
  keywords: words(
    "and break do else elseif end false for function goto if in local nil not or repeat return then true until while",
  ),
};

const GRAMMARS = new Map<string, Grammar>();
const register = (grammar: Grammar, names: string) => {
  for (const name of names.split(" ")) GRAMMARS.set(name, grammar);
};
register(JS, "js javascript jsx mjs cjs ts typescript tsx mts cts");
register(PYTHON, "py python python3 pyi");
register(RUST, "rs rust");
register(GO, "go golang");
register(C_FAMILY, "c h cpp c++ cc cxx hpp java cs csharp kotlin kt swift scala objc");
register(C_STRINGS, "php dart groovy");
register(SHELL, "sh bash zsh fish shell console");
register(POWERSHELL, "powershell pwsh ps1 ps");
register(SQL, "sql sqlite postgres postgresql mysql plsql");
register(JSON_LIKE, "json jsonc json5 jsonl");
register(YAML, "yaml yml");
register(TOML, "toml");
register(INI, "ini conf cfg properties env dotenv");
register(CSS, "css scss less");
register(DOCKERFILE, "dockerfile docker");
register(RUBY, "rb ruby");
register(LUA, "lua");
const MARKUP = words("html htm xhtml xml svg vue");
const DIFF = words("diff patch");

const isWord = (c: string) =>
  (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") || (c >= "0" && c <= "9") || c === "_" || c === "$";
const isDigit = (c: string) => c >= "0" && c <= "9";
const isSpace = (c: string) => c === " " || c === "\t" || c === "\n" || c === "\r";

function scan(code: string, g: Grammar): Token[] {
  const out: Token[] = [];
  const n = code.length;
  let plain = "";
  let i = 0;
  const push = (kind: TokenKind, text: string) => {
    if (plain) {
      out.push({ text: plain });
      plain = "";
    }
    out.push({ kind, text });
  };
  outer: while (i < n) {
    const c = code[i];
    for (const [open, close] of g.block ?? []) {
      if (!code.startsWith(open, i)) continue;
      const end = code.indexOf(close, i + open.length);
      const stop = end < 0 ? n : end + close.length;
      push("com", code.slice(i, stop));
      i = stop;
      continue outer;
    }
    for (const start of g.line ?? []) {
      if (!code.startsWith(start, i)) continue;
      if (g.commentNeedsSpace && i > 0 && !isSpace(code[i - 1])) continue;
      const end = code.indexOf("\n", i);
      const stop = end < 0 ? n : end;
      push("com", code.slice(i, stop));
      i = stop;
      continue outer;
    }
    if (g.quotes?.includes(c)) {
      if (g.triple && code.startsWith(c + c + c, i)) {
        const end = code.indexOf(c + c + c, i + 3);
        const stop = end < 0 ? n : end + 3;
        push("str", code.slice(i, stop));
        i = stop;
        continue;
      }
      if (c === "'" && g.charLiteral) {
        const literal = /^'(?:\\[^\n][^'\n]{0,8}|[^'\\\n])'/.exec(code.slice(i, i + 12));
        if (literal) {
          push("str", literal[0]);
          i += literal[0].length;
        } else {
          plain += c;
          i++;
        }
        continue;
      }
      const spans = !!g.multiline?.includes(c);
      let j = i + 1;
      while (j < n && code[j] !== c) {
        if (code[j] === "\\") j++;
        else if (code[j] === "\n" && !spans) break;
        j++;
      }
      // 可跨行的引号没找到另一半时只当普通字符，否则一个撇号会把后面整块染成字符串。
      // An unmatched quote that may span lines stays plain, or one apostrophe would colour the rest of the block.
      if (spans && j >= n) {
        plain += c;
        i++;
        continue;
      }
      const stop = Math.min(n, j < n && code[j] === c ? j + 1 : j);
      const key = g.keyStrings && /^\s*:/.test(code.slice(stop, stop + 8));
      push(key ? "kw" : "str", code.slice(i, stop));
      i = stop;
      continue;
    }
    if (isDigit(c) && (i === 0 || !isWord(code[i - 1]))) {
      let j = i + 1;
      while (j < n && (isWord(code[j]) || (code[j] === "." && j + 1 < n && isDigit(code[j + 1])))) j++;
      push("num", code.slice(i, j));
      i = j;
      continue;
    }
    if (isWord(c)) {
      let j = i + 1;
      while (j < n && isWord(code[j])) j++;
      const word = code.slice(i, j);
      if (g.keywords?.has(g.ignoreCase ? word.toLowerCase() : word)) push("kw", word);
      else plain += word;
      i = j;
      continue;
    }
    plain += c;
    i++;
  }
  if (plain) out.push({ text: plain });
  return out;
}

function markup(code: string): Token[] {
  const out: Token[] = [];
  const pattern = /<!--[\s\S]*?(?:-->|$)|<\/?[A-Za-z][\w:.-]*|\/?>|"[^"\n]*"|'[^'\n]*'/g;
  let at = 0;
  let inTag = false;
  for (const match of code.matchAll(pattern)) {
    const text = match[0];
    const index = match.index ?? 0;
    let kind: TokenKind | undefined;
    if (text.startsWith("<!--")) kind = inTag ? undefined : "com";
    else if (text.startsWith("<")) {
      kind = "kw";
      inTag = true;
    } else if (text.endsWith(">")) {
      kind = inTag ? "kw" : undefined;
      inTag = false;
    } else kind = inTag ? "str" : undefined;
    if (!kind) continue;
    if (index > at) out.push({ text: code.slice(at, index) });
    out.push({ kind, text });
    at = index + text.length;
  }
  if (at < code.length) out.push({ text: code.slice(at) });
  return out;
}

function diff(code: string): Token[] {
  const out: Token[] = [];
  let at = 0;
  while (at < code.length) {
    const end = code.indexOf("\n", at);
    const stop = end < 0 ? code.length : end + 1;
    const line = code.slice(at, stop);
    const kind: TokenKind | undefined = /^(?:@@|diff |index |\+\+\+(?: |$)|---(?: |$))/m.test(line)
      ? "meta"
      : line[0] === "+"
        ? "add"
        : line[0] === "-"
          ? "del"
          : undefined;
    out.push(kind ? { kind, text: line } : { text: line });
    at = stop;
  }
  return out;
}

/** 围栏信息串里的语言名：取第一个词，小写 / The language of a fence info string: its first word, lower-cased. */
export function fenceLanguage(info: string): string {
  return (info.trim().match(/^[\w+#.-]+/)?.[0] ?? "").toLowerCase().slice(0, 24);
}

export function highlight(code: string, lang?: string): Token[] {
  const name = (lang ?? "").toLowerCase();
  if (!name || !code || code.length > MAX_HIGHLIGHT_CHARS) return [{ text: code }];
  if (MARKUP.has(name)) return markup(code);
  if (DIFF.has(name)) return diff(code);
  const grammar = GRAMMARS.get(name);
  return grammar ? scan(code, grammar) : [{ text: code }];
}
