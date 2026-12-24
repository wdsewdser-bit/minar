import assert from "node:assert/strict";
import { test } from "node:test";
import { fenceLanguage, highlight, MAX_HIGHLIGHT_CHARS, type Token } from "../src/highlightCore.ts";

const kinds = (tokens: Token[], kind: string) => tokens.filter((t) => t.kind === kind).map((t) => t.text);
const joined = (tokens: Token[]) => tokens.map((t) => t.text).join("");

test("片段拼回去等于原文，不认识的语言和没有语言都原样返回", () => {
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

test("关键字、字符串、注释、数字各归各类", () => {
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

test("Rust 的生命周期不是字符串，shell 里的撇号不会把后面整块染色", () => {
  const rust = highlight("fn f<'a>(x: &'a str) -> char { 'x' }", "rust");
  assert.deepEqual(kinds(rust, "str"), ["'x'"]);
  const sh = highlight("echo don't stop\nif true; then ls; fi", "bash");
  assert.deepEqual(kinds(sh, "str"), []);
  assert.deepEqual(kinds(sh, "kw"), ["if", "then", "fi"]);
  // URL 里的 # 和 shell 的 $# 不是注释 / A '#' inside a URL or in $# is not a comment.
  assert.deepEqual(kinds(highlight("url: http://x/#frag # real", "yaml"), "com"), ["# real"]);
});

test("JSON 的键和值分开，差异按行分增删", () => {
  const json = highlight('{"a": "b", "n": 1.5, "t": true}', "json");
  assert.deepEqual(kinds(json, "kw"), ['"a"', '"n"', '"t"', "true"]);
  assert.deepEqual(kinds(json, "str"), ['"b"']);
  assert.deepEqual(kinds(json, "num"), ["1.5"]);
  const diff = highlight("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same\n", "diff");
  assert.deepEqual(kinds(diff, "meta"), ["--- a/x\n", "+++ b/x\n", "@@ -1 +1 @@\n"]);
  assert.deepEqual(kinds(diff, "del"), ["-old\n"]);
  assert.deepEqual(kinds(diff, "add"), ["+new\n"]);
});

test("过长的代码不着色，围栏信息只取第一个词", () => {
  const long = "const x = 1;\n".repeat(Math.ceil(MAX_HIGHLIGHT_CHARS / 13) + 1);
  assert.equal(highlight(long, "ts").length, 1);
  assert.equal(fenceLanguage(' TypeScript title="a.ts"'), "typescript");
  assert.equal(fenceLanguage("c++"), "c++");
  assert.equal(fenceLanguage("{.python}"), "");
  assert.equal(fenceLanguage(""), "");
});
