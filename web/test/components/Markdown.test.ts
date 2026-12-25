import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { htmlOf } from "../helpers/html.ts";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { Markdown, createBlockParser, reuseBlocks } = await load("/src/components/Markdown.tsx");

/** A fresh parser has nothing to reuse, so this is the full parse. */
const parseBlocks = (text: string) => createBlockParser()(text);

const { stripNotes } = await load("/src/features/timeline/turnFlow.ts");

const { load: loadMounted, nodes, solid } = await mountServer();

const { Markdown: MountedMarkdown } = await loadMounted("/src/components/Markdown.tsx");

test("real Markdown rendering supports bold, lists, code blocks and safe links", () => {
  const html = renderToString(() =>
    Markdown({
      text: "**bold**\n\n- one\n- two\n\n1. first\n2. second\n\n\x60\x60\x60js\nconst x = 1;\n\x60\x60\x60\n\n[site](https://example.com)",
    }),
  );
  for (const pattern of [
    /<strong[^>]*>bold<\/strong>/,
    /<ul/,
    /<ol/,
    /<li/,
    /<pre[^>]*><code/,
    /href="https:\/\/example.com"/,
    /noopener noreferrer/,
  ])
    assert.match(html, pattern);
});

test("raw HTML, script tags, event attributes, javascript/data URLs are inert", () => {
  const html = renderToString(() =>
    Markdown({
      text: "<script>window.INJECTED=true</script>\n<img src=x onerror=alert(1)>\n\n[x](javascript:alert) [x](data:text/html,bad) [ok](/relative)",
    }),
  );
  assert(!html.includes("<script>"));
  assert(!html.includes("<img"));
  assert.match(html, /&lt;script/);
  assert(!/href="(?:javascript|data):/i.test(html));
  assert.match(html, /href="\/relative"/);
});

test("headings, GFM tables, rules and quotes render; code pipes stay in one cell", () => {
  const html = renderToString(() =>
    Markdown({ text: "## Title\ntext\n|a|b|\n|---|--:|\n|\x60x|y\x60|2|\n\n---\n> quoted" }),
  );
  for (const pattern of [
    /md-h2[^>]*>(<!--[^>]*-->)*Title/,
    /<table/,
    /<th[^>]*>(<!--[^>]*-->)*a/,
    /x\|y/,
    /text-align:right/,
    /<hr/,
    /<blockquote/,
  ])
    assert.match(html, pattern);
  assert.equal((html.match(/<td/g) || []).length, 2);
  assert(!html.includes("##"));
});

test("inline notes are hidden, quoted ones are kept", () => {
  assert.equal(stripNotes('done\n\n<note kind="progress" evidence="1">a \x60b\x60</note>'), "done");
  assert.equal(stripNotes('tail <note kind="progress">half'), "tail");
  assert.equal(stripNotes('use \x60<note kind="x">y</note>\x60'), 'use \x60<note kind="x">y</note>\x60');
  assert.equal(stripNotes("a < b <notes>"), "a < b <notes>");
});

test("incremental block parser matches full parse through partial delimiters and replacements", async () => {
  const parse = createBlockParser();
  const text =
    "# title\r\n\r\nintro\n- a\n\n- b\n\n|a|b|\n|---|---|\n|x|y|\n\n> c\n\n\x60\x60\x60ts\nbody\n\x60\x60\x60\n\nend";
  for (let i = 0; i <= text.length; i++)
    assert.deepEqual(parse(text.slice(0, i)), parseBlocks(text.slice(0, i)), "prefix " + i);
  parse("intro\n# heading\n\ntail");
  assert.deepEqual(parse("intro\ncontinued"), parseBlocks("intro\ncontinued"));
  const before = parse(text);
  assert.equal(parse(text + " more")[0], before[0]);
  assert.deepEqual(parse("changed\n\n" + text), parseBlocks("changed\n\n" + text));
});

test("streamed appends keep earlier blocks and rebuild only the changed tail", async () => {
  const first = reuseBlocks([], parseBlocks("# T\n\nsame\n\nsame\n\n- a\n- b\n\ntail"));
  assert.notEqual(first[1], first[2], "identical paragraphs stay distinct objects");
  const second = reuseBlocks(first, parseBlocks("# T\n\nsame\n\nsame\n\n- a\n- b\n\ntail grows\n\nnew"));
  assert.equal(second.length, 6);
  for (const i of [0, 1, 2, 3]) assert.equal(second[i], first[i], "block " + i + " is reused");
  assert.notEqual(second[4], first[4]);
  assert.equal(second[4].text, "tail grows");
  const third = reuseBlocks(second, parseBlocks("# T\n\nsame\n\nsame\n\n- a\n- c\n\ntail grows\n\nnew"));
  assert.notEqual(third[3], second[3], "a changed list item rebuilds that list");
  assert.equal(third[4], second[4]);
  assert.equal(third[5], second[5]);
  const table = reuseBlocks([], parseBlocks("|a|b|\n|---|--:|\n|1|2|"));
  assert.equal(reuseBlocks(table, parseBlocks("|a|b|\n|---|--:|\n|1|2|"))[0], table[0]);
  assert.notEqual(reuseBlocks(table, parseBlocks("|a|b|\n|---|--:|\n|1|3|"))[0], table[0]);
});

test("code blocks show their language, a copy button and coloured tokens as text", async () => {
  const html = renderToString(() =>
    Markdown({ text: '\x60\x60\x60ts\nconst x = "<b>"; // note\n\x60\x60\x60\n\n\x60\x60\x60\nplain\n\x60\x60\x60' }),
  );
  assert.match(html, /md-code-lang[^>]*>(<!--[^>]*-->)*ts</);
  assert.match(html, /<button[^>]*md-code-copy[^>]*>(<!--[^>]*-->)*Copy/);
  assert.match(html, /<span[^>]*class="tk-kw"[^>]*>const<\/span>/);
  assert.match(html, /<span[^>]*class="tk-com"[^>]*>\/\/ note<\/span>/);
  assert.match(html, /tk-str[^>]*>&quot;&lt;b>&quot;|tk-str[^>]*>"&lt;b>"|tk-str[^>]*>&quot;&lt;b&gt;&quot;/);
  assert(!html.includes("<b>"));
  assert.equal((html.match(/<pre[^>]*><code/g) || []).length, 2);
  const first = reuseBlocks([], parseBlocks("\x60\x60\x60js\nx\n\x60\x60\x60"));
  assert.equal(first[0].lang, "js");
  assert.equal(reuseBlocks(first, parseBlocks("\x60\x60\x60js\nx\n\x60\x60\x60"))[0], first[0]);
  assert.notEqual(
    reuseBlocks(first, parseBlocks("\x60\x60\x60py\nx\n\x60\x60\x60"))[0],
    first[0],
    "a changed language rebuilds the block",
  );
});

test("a longer fence keeps shorter fences inside it; only a bare fence closes", async () => {
  const F = "\x60\x60\x60";
  const nested = parseBlocks(F + "\x60md\n" + F + "js\nx\n" + F + "\n" + F + "\x60\n\nafter");
  assert.equal(nested.length, 2);
  assert.equal(nested[0].kind, "code");
  assert.equal(nested[0].lang, "md");
  assert.equal(nested[0].text, F + "js\nx\n" + F);
  assert.equal(nested[1].text, "after");
  const info = parseBlocks(F + "\na\n" + F + "js\nb\n" + F + "\n\nafter");
  assert.equal(info.length, 2);
  assert.equal(info[0].text, "a\n" + F + "js\nb");
  assert.equal(parseBlocks(F + "js\nopen while streaming")[0].text, "open while streaming");
});

test("indented list items nest instead of flattening or splitting the list", async () => {
  const src = "1. a\n   - x\n   - y\n2. b";
  const list = parseBlocks(src);
  assert.equal(list.length, 1);
  assert.equal(list[0].kind, "ol");
  assert.deepEqual(list[0].items, ["a", "x", "y", "b"]);
  assert.deepEqual(list[0].depths, [0, 1, 1, 0]);
  const html = renderToString(() => Markdown({ text: src }));
  assert.equal((html.match(/<ol/g) || []).length, 1);
  assert.equal((html.match(/<ul/g) || []).length, 1);
  assert.match(html, /<ol[\s\S]*a[\s\S]*<ul[\s\S]*x[\s\S]*y[\s\S]*<\/ul>[\s\S]*<\/li>[\s\S]*b[\s\S]*<\/ol>/);
  assert.equal(parseBlocks("- a\n- b")[0].depths, undefined);
  assert.deepEqual(parseBlocks("- a\n  - b\n    - c\n  - d\n- e")[0].depths, [0, 1, 2, 1, 0]);
  const first = reuseBlocks([], list);
  assert.equal(reuseBlocks(first, parseBlocks(src))[0], first[0]);
  const split = parseBlocks("1. a\n- x\n2. b");
  assert.deepEqual(
    split.map((b: { kind: string }) => b.kind),
    ["ol", "ul", "ol"],
  );
});

test("loose numbered lists stay one list and interrupted lists keep their start number", async () => {
  const F = "\x60\x60\x60";
  const loose = parseBlocks("1. first\n\n2. second\n\n3. third");
  assert.equal(loose.length, 1);
  assert.equal(loose[0].kind, "ol");
  assert.deepEqual(loose[0].items, ["first", "second", "third"]);
  assert.equal(
    (renderToString(() => Markdown({ text: "1. first\n\n2. second\n\n3. third" })).match(/<ol/g) || []).length,
    1,
  );
  const src = "1. step\n" + F + "sh\nls\n" + F + "\n2. next";
  const split = parseBlocks(src);
  assert.deepEqual(
    split.map((b: { kind: string }) => b.kind),
    ["ol", "code", "ol"],
  );
  assert.equal(split[2].start, 2);
  assert.match(
    renderToString(() => Markdown({ text: src })),
    /<ol[^>]*start="2"/,
  );
  assert.equal(parseBlocks("3. foo")[0].start, 3);
  assert.match(
    renderToString(() => Markdown({ text: "3. a\n   - x" })),
    /<ol[^>]*start="3"/,
  );
  assert.equal(parseBlocks("1. a\n2. b")[0].start, undefined);
  assert.deepEqual(
    parseBlocks("1. a\n\n- x").map((b: { kind: string }) => b.kind),
    ["ol", "ul"],
  );
  assert.deepEqual(parseBlocks("1. a\n\n   - x\n\n2. b")[0].depths, [0, 1, 0]);
  assert.deepEqual(
    parseBlocks("1. a\n\ntext").map((b: { kind: string }) => b.kind),
    ["ol", "paragraph"],
  );
});

test("a line opening with inline triple-backtick code is not a fence", async () => {
  const F = "\x60\x60\x60";
  const src = F + "bash" + F + "\nrest of message";
  const parsed = parseBlocks(src);
  assert(!parsed.some((b: { kind: string }) => b.kind === "code"));
  const html = renderToString(() => Markdown({ text: src }));
  assert(!html.includes("<pre"));
  assert.match(html, /rest of message/);
  assert.equal(parseBlocks("run\n" + F + "npm install" + F + " then\nmore").length, 1);
  const span = renderToString(() => Markdown({ text: F + "npm install" + F + " then run it, or \x60ls\x60" }));
  assert.match(span, /<code[^>]*>(<!--[^>]*-->)*npm install(<!--[^>]*-->)*<\/code>/);
  assert(!span.includes("\x60"));
  assert.match(span, /<code[^>]*>(<!--[^>]*-->)*ls(<!--[^>]*-->)*<\/code>/);
  const fenced = parseBlocks(F + "js\nx\n" + F);
  assert.equal(fenced.length, 1);
  assert.equal(fenced[0].kind, "code");
  assert.equal(fenced[0].lang, "js");
});

test("link URLs keep balanced parentheses", () => {
  const html = renderToString(() =>
    Markdown({ text: "[Rust](https://en.wikipedia.org/wiki/Rust_(programming_language)) end" }),
  );
  assert.match(html, /href="https:\/\/en.wikipedia.org\/wiki\/Rust_\(programming_language\)"/);
  assert.doesNotMatch(html, /<\/a>(<!--[^>]*-->)*\)/);
  assert.match(
    renderToString(() => Markdown({ text: "[x](https://a.b/c) (aside)" })),
    /href="https:\/\/a.b\/c"/,
  );
  assert.doesNotMatch(
    renderToString(() => Markdown({ text: "[x](javascript:alert(1))" })),
    /href=/,
  );
});

test("a list cannot absorb a thematic break or the header of a table", async () => {
  const kinds = (text: string) => parseBlocks(text).map((b: { kind: string }) => b.kind);
  for (const marker of ["-", "*"]) {
    for (const gap of ["\n", "\n\n"]) {
      assert.deepEqual(kinds("- first" + gap + [marker, marker, marker].join(" ") + "\n\n- last"), ["ul", "hr", "ul"]);
    }
  }
  assert.deepEqual(kinds("- first\n\n- header | B\n---|---\na|b"), ["ul", "table"]);
  assert.deepEqual(kinds("1. first\n\n2. header | B\n---|---\na|b"), ["ol", "table"]);
});

test("inline code only matches whole runs of the same width on one line", () => {
  const render = (text: string) => htmlOf(() => Markdown({ text }));
  const tick = "\x60";
  assert.doesNotMatch(render("a " + tick.repeat(3) + "x" + tick.repeat(2) + " b"), /<code/);
  assert.doesNotMatch(render("a " + tick.repeat(2) + "x" + tick.repeat(3) + " b"), /<code/);
  assert.doesNotMatch(render("a " + tick + "x\nb" + tick + " c"), /<code/);
  assert.match(render("a " + tick.repeat(2) + "x" + tick + "y" + tick.repeat(2) + " b"), /<code[^>]*>x\x60y<\/code>/);
  const run = tick.repeat(20_000),
    tail = "prefix " + run + "x".repeat(20_000);
  assert.ok(render(tail).includes(tail));
  assert.match(render(tail + run + " **done**"), /<code[^>]*>x{20000}<\/code> <strong[^>]*>done<\/strong>/);
});

test("a delta rebuilds only the block it touches", () => {
  const [text, setText] = solid.createSignal("# 标题\n\n第一段\n\n- 条目\n\n```js\nlet a = 1;\n```\n\n尾段");
  const { root, dispose } = mountWith(nodes, MountedMarkdown, {
    get text() {
      return text();
    },
    streaming: true,
  });
  const body = root.children[0];
  const kept = (delta: string) => {
    const before = [...body.children];
    setText(text() + delta);
    return before.map((node) => body.children.includes(node));
  };
  assert.deepEqual(kept("Continue"), [true, true, true, true, false]);
  assert.deepEqual(kept("\n\n新段"), [true, true, true, true, true]);
  assert.equal(textOf(body.children[5]), "新段");
  dispose();
});

test("a code block keeps its colours while it grows and colours the new part every 100 ms", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const [text, setText] = solid.createSignal("```js\nlet a = 1;");
  const { root, dispose } = mountWith(nodes, MountedMarkdown, {
    get text() {
      return text();
    },
    streaming: true,
  });
  const body = root.children[0],
    box = body.children[0];
  const code = () => findAll(body, (node) => node.tag === "code")[0];
  const words = () => findAll(code(), (node) => node.tag === "span").map(textOf);
  const firstWord = () => findAll(code(), (node) => node.tag === "span")[0];
  assert.deepEqual(words(), ["let", "1"]);
  for (const delta of ["\nlet b", " = 2;"]) {
    setText(text() + delta);
    t.mock.timers.tick(60);
    assert.equal(textOf(code()), text().slice(6), "new text shows at once");
  }
  assert.ok(body.children[0] === box, "the box and its copy button stay");
  assert.deepEqual(words(), ["let", "1", "let", "2"], "a steady stream still gets coloured");
  const settled = firstWord();
  setText(text() + "\nlet c = 3;");
  assert.ok(firstWord() === settled, "a delta does not rebuild the coloured part");
  t.mock.timers.tick(100);
  assert.deepEqual(words(), ["let", "1", "let", "2", "let", "3"]);
  assert.ok(firstWord() === settled, "nor does the next colouring rebuild finished lines");
  setText(text() + "\n```\n\nDone");
  assert.deepEqual(words(), ["let", "1", "let", "2", "let", "3"], "a finished block is coloured right away");
  dispose();
});
