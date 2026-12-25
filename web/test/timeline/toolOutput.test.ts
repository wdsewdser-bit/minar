import assert from "node:assert/strict";
import { test } from "node:test";
import { formatToolDisplay, formatToolOutput } from "../../src/features/timeline/toolOutput.ts";
import { toolVerb } from "../../src/lib/toolNames.ts";

test("read 结果只显示带行号正文", () => {
  const raw = JSON.stringify({
    blake3: "x",
    bytes: 10,
    content: "a\r\nb",
    end_line: 2,
    start_line: 1,
    path: "src/a.rs",
    numbered_content: "1: a\r\n2: b",
  });
  const out = formatToolOutput(raw);
  assert.equal(out, "src/a.rs · 第 1–2 行\n\n1: a\n2: b");
  assert.ok(!out.includes("blake3"));
});
test("普通 JSON 缩进显示，纯文本原样", () => {
  assert.equal(formatToolOutput('{"ok":true}'), '{\n  "ok": true\n}');
  assert.equal(formatToolOutput("hello"), "hello");
});

test("截断的读文件 JSON 优先恢复带行号正文，包括未闭合的字符串", () => {
  const raw = JSON.stringify({ content: "plain", numbered_content: '1: a\r\n2: "b"\n3: \\n literal' }).slice(0, -2);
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
  assert.equal(formatToolDisplay({ summary: "hello", body: "hello", kind: "text" }), "hello");
});

test("MCP 卡片优先展开服务端 display 中的文本块，并美化其中的 JSON", () => {
  const content = [
    { type: "text", text: "座位状态\r\n当前可用" },
    { type: "image", data: "encoded" },
    { type: "text", text: '{"seat":{"ready":true},"content":"必须保留此 JSON 字段"}' },
  ];
  const body = JSON.stringify({ content }, null, 2);
  assert.equal(
    formatToolDisplay({ summary: "{", body, kind: "json" }, "mcp__anode_seat_status"),
    '座位状态\n当前可用\n\n{\n  "seat": {\n    "ready": true\n  },\n  "content": "必须保留此 JSON 字段"\n}',
  );
});

test("MCP 卡片兼容裸 content 数组、纯文本及无文本块的结果", () => {
  const tool = "mcp__fixture__result";
  assert.equal(formatToolOutput([{ type: "text", text: "[1,2]" }], tool), "[\n  1,\n  2\n]");
  assert.equal(formatToolOutput('[{"type":"text","text":"42"}]', tool), "42");
  assert.equal(formatToolOutput("plain\r\ntext", tool), "plain\ntext");
  const nonText = [{ type: "resource_link", uri: "example://a" }];
  assert.equal(formatToolOutput(nonText, tool), JSON.stringify(nonText, null, 2));
  assert.equal(
    formatToolOutput([{ type: "text", text: "[1,2]" }], "bash"),
    JSON.stringify([{ type: "text", text: "[1,2]" }], null, 2),
  );
});

test("activity rows lead with a two-character verb and keep unknown tools generic", () => {
  assert.equal(toolVerb("read"), "读取");
  assert.equal(toolVerb("bash"), "运行");
  assert.equal(toolVerb("run_code"), "运行");
  assert.equal(toolVerb("edit"), "编辑");
  assert.equal(toolVerb("apply_patch"), "编辑");
  assert.equal(toolVerb("write"), "写入");
  assert.equal(toolVerb("grep"), "搜索");
  assert.equal(toolVerb("glob"), "搜索");
  assert.equal(toolVerb("web_fetch"), "联网");
  assert.equal(toolVerb("mcp__anode_seat_status"), "工具");
  assert.equal(toolVerb("thread_read_all"), "读取");
  assert.equal(toolVerb("spreadsheet"), "工具");
});
