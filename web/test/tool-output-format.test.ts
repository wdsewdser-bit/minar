import { test } from "node:test";
import assert from "node:assert/strict";
import { formatToolDisplay, formatToolOutput } from "../src/toolOutputCore.ts";

test("read 结果只显示带行号正文", () => {
  const raw = JSON.stringify({ blake3: "x", bytes: 10, content: "a\r\nb", end_line: 2, start_line: 1, path: "src/a.rs", numbered_content: "1: a\r\n2: b" });
  const out = formatToolOutput(raw);
  assert.equal(out, "src/a.rs · 第 1–2 行\n\n1: a\n2: b");
  assert.ok(!out.includes("blake3"));
});
test("普通 JSON 缩进显示，纯文本原样", () => {
  assert.equal(formatToolOutput('{"ok":true}'), '{\n  "ok": true\n}');
  assert.equal(formatToolOutput("hello"), "hello");
});

test("截断的读文件 JSON 优先恢复带行号正文，包括未闭合的字符串", () => {
  const raw = JSON.stringify({content:"plain", numbered_content:'1: a\r\n2: "b"\n3: \\n literal'}).slice(0,-2);
  assert.equal(formatToolOutput(raw), '1: a\n2: "b"\n3: \\n literal');
  assert.equal(formatToolOutput('{"content":"one\\r\\ntwo","start_line":'), "one\ntwo");
});

test("无法提取正文字段时，截断 JSON 仍反转义换行与引号", () => {
  const raw = '{"message":"one\\r\\n\\"two\\"\\n\\"content\\":\\"fake';
  assert.equal(formatToolOutput(raw), '{"message":"one\n"two"\n"content":"fake');
});

test("formatToolDisplay 优先渲染服务端下发的摘要与正文，缺失时返回 null 以便回退", () => {
  assert.equal(formatToolDisplay(undefined), null);
  assert.equal(formatToolDisplay(null), null);
  assert.equal(
    formatToolDisplay({ summary: "src/a.rs · 第 1–2 行", body: "1: a\r\n2: b", kind: "rust" }),
    "src/a.rs · 第 1–2 行\n\n1: a\n2: b",
  );
  assert.equal(
    formatToolDisplay({ summary: "hello", body: "hello", kind: "text" }),
    "hello",
  );
});
