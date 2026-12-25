import assert from "node:assert/strict";
import { test } from "node:test";
import { createHighlighter, fenceLanguage, MAX_HIGHLIGHT_CHARS, type Token } from "../../src/lib/highlight.ts";

const highlight = (code: string, lang: string) => createHighlighter()(code, lang);
const kinds = (tokens: Token[], kind: string) => tokens.filter((t) => t.kind === kind).map((t) => t.text);
const joined = (tokens: Token[]) => tokens.map((t) => t.text).join("");
/** The colour of every character, however the text is cut into pieces. */
const colours = (tokens: Token[]) => tokens.flatMap((t) => [...t.text].map((char) => [char, t.kind]));

test("the pieces make the original text again; an unknown or a missing language returns it as it is", () => {
  const samples: [string, string][] = [
    // biome-ignore lint/suspicious/noTemplateCurlyInString: the sample is source text
    ["ts", "const a = `tpl ${x}`; // c\n/* b */ let s = 'it\\'s';"],
    ["py", "def f(x):\n    '''doc'''\n    return x # c\n"],
    ["rust", "fn f<'a>(x: &'a str) -> char { 'x' }"],
    ["bash", "echo don't stop # not closed\nls"],
    ["sql", "SELECT * FROM t -- c\nWHERE a = 'x'"],
    ["json", '{"a": 1, "b": "x", "c": null}'],
    ["html", '<a href="x">t</a><!-- c -->'],
    ["diff", "@@ -1 +1 @@\n-old\n+new\n same"],
    ["yaml", "a: 1 # c\nurl: http://x/#frag\n"],
    ["nosuchlang", "plain <b> text"],
    ["", "plain"],
  ];
  for (const [lang, code] of samples) assert.equal(joined(highlight(code, lang)), code, lang);
  assert.deepEqual(highlight("x = 1", "nosuchlang"), [{ text: "x = 1" }]);
  assert.deepEqual(highlight("x = 1", ""), [{ text: "x = 1" }]);
});

test("keywords, strings, comments and numbers get their own classes", () => {
  const ts = highlight('const n = 42; // why\nreturn "a // b";', "ts");
  assert.deepEqual(kinds(ts, "kw"), ["const", "return"]);
  assert.deepEqual(kinds(ts, "num"), ["42"]);
  assert.deepEqual(kinds(ts, "com"), ["// why"]);
  assert.deepEqual(kinds(ts, "str"), ['"a // b"']);
  const py = highlight('x = """a\nb""" # tail\nif x: pass', "python");
  assert.deepEqual(kinds(py, "str"), ['"""a\nb"""']);
  assert.deepEqual(kinds(py, "com"), ["# tail"]);
  assert.deepEqual(kinds(py, "kw"), ["if", "pass"]);
  assert.deepEqual(kinds(highlight("select a from t", "sql"), "kw"), ["select", "from"]);
});

test("a lifetime in Rust is no string, and an apostrophe in a shell command does not colour the rest", () => {
  const rust = highlight("fn f<'a>(x: &'a str) -> char { 'x' }", "rust");
  assert.deepEqual(kinds(rust, "str"), ["'x'"]);
  const sh = highlight("echo don't stop\nif true; then ls; fi", "bash");
  assert.deepEqual(kinds(sh, "str"), []);
  assert.deepEqual(kinds(sh, "kw"), ["if", "then", "fi"]);
  // A '#' inside a URL or in $# is not a comment.
  assert.deepEqual(kinds(highlight("url: http://x/#frag # real", "yaml"), "com"), ["# real"]);
});

test("keys and values of JSON differ, and a diff is coloured line by line", () => {
  const json = highlight('{"a": "b", "n": 1.5, "t": true}', "json");
  assert.deepEqual(kinds(json, "kw"), ['"a"', '"n"', '"t"', "true"]);
  assert.deepEqual(kinds(json, "str"), ['"b"']);
  assert.deepEqual(kinds(json, "num"), ["1.5"]);
  const diff = highlight("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same\n", "diff");
  assert.deepEqual(kinds(diff, "meta"), ["--- a/x\n", "+++ b/x\n", "@@ -1 +1 @@\n"]);
  assert.deepEqual(kinds(diff, "del"), ["-old\n"]);
  assert.deepEqual(kinds(diff, "add"), ["+new\n"]);
});

test("very long code gets no colours, and only the first word after the fence counts", () => {
  const long = "const x = 1;\n".repeat(Math.ceil(MAX_HIGHLIGHT_CHARS / 13) + 1);
  assert.equal(highlight(long, "ts").length, 1);
  assert.equal(fenceLanguage(' TypeScript title="a.ts"'), "typescript");
  assert.equal(fenceLanguage("c++"), "c++");
  assert.equal(fenceLanguage("{.python}"), "");
  assert.equal(fenceLanguage(""), "");
});

test("a growing text gets the colours of the whole and keeps the pieces of its finished lines", () => {
  const samples: [lang: string, code: string][] = [
    ["ts", "/* a\n b */ const a = `x\n1`;\nlet b = 'c'; // d\nreturn 2;\n"],
    ["py", "def f(x):\n  '''doc\n  1'''\n  return x # c\n\ny = 3\n"],
    ["bash", "echo don't stop\nif true; then ls; fi\nexport A=1\n"],
    ["json", '{\n  "a": 1,\n  "b": "x"\n}\n'],
    ["html", '<a\n  href="x"\n>\nt "1"\n</a>\n<!-- c\n -->\n<b>\n'],
    ["diff", "@@ -1 +1 @@\n-old\n+new\n same\n"],
  ];
  for (const [lang, code] of samples) {
    const grow = createHighlighter();
    for (let end = 1; end <= code.length; end++)
      assert.deepEqual(
        colours(grow(code.slice(0, end), lang)),
        colours(highlight(code.slice(0, end), lang)),
        `${lang} after ${end} characters`,
      );
  }
  const grow = createHighlighter();
  const lines = "let a = 1;\nlet b = 2;\n";
  const before = grow(lines, "ts");
  const after = grow(lines + "let c", "ts");
  assert.ok(before.every((token, i) => token === after[i]));
  assert.deepEqual(kinds(grow("const x", "ts"), "kw"), ["const"], "another text starts anew");
  assert.deepEqual(kinds(grow("const x", "py"), "kw"), [], "another language too");
});
