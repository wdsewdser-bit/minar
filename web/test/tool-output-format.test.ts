import { test } from "node:test";
import assert from "node:assert/strict";
import { formatToolOutput } from "../src/toolOutputCore.ts";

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
