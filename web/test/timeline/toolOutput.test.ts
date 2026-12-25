import assert from "node:assert/strict";
import { test } from "node:test";
import { formatToolDisplay, formatToolOutput } from "../../src/features/timeline/toolOutput.ts";
import { toolVerb } from "../../src/lib/toolNames.ts";

test("the result of read shows only the numbered text", () => {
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
  assert.equal(out, "src/a.rs · lines 1–2\n\n1: a\n2: b");
  assert.ok(!out.includes("blake3"));
});
test("JSON is indented, plain text stays as it is", () => {
  assert.equal(formatToolOutput('{"ok":true}'), '{\n  "ok": true\n}');
  assert.equal(formatToolOutput("hello"), "hello");
});

test("a cut result of read gives back its numbered text, also from a string that was not closed", () => {
  const raw = JSON.stringify({ content: "plain", numbered_content: '1: a\r\n2: "b"\n3: \\n literal' }).slice(0, -2);
  assert.equal(formatToolOutput(raw), '1: a\n2: "b"\n3: \\n literal');
  assert.equal(formatToolOutput('{"content":"one\\r\\ntwo","start_line":'), "one\ntwo");
});

test("cut JSON without a field for the text still gets its line breaks and quotes back", () => {
  const raw = '{"message":"one\\r\\n\\"two\\"\\n\\"content\\":\\"fake';
  assert.equal(formatToolOutput(raw), '{"message":"one\n"two"\n"content":"fake');
});

test("formatToolDisplay takes the summary and the text from the server, and returns null without them", () => {
  assert.equal(formatToolDisplay(undefined), null);
  assert.equal(formatToolDisplay(null), null);
  assert.equal(
    formatToolDisplay({ summary: "src/a.rs · lines 1–2", body: "1: a\r\n2: b", kind: "rust" }),
    "src/a.rs · lines 1–2\n\n1: a\n2: b",
  );
  assert.equal(formatToolDisplay({ summary: "hello", body: "hello", kind: "text" }), "hello");
});

test("an MCP card shows the text blocks that the server prepared, and indents JSON in them", () => {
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

test("an MCP card also takes a bare content array, plain text and a result without text", () => {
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
  assert.equal(toolVerb("read"), "Read");
  assert.equal(toolVerb("bash"), "Shell");
  assert.equal(toolVerb("run_code"), "Shell");
  assert.equal(toolVerb("edit"), "Edit");
  assert.equal(toolVerb("apply_patch"), "Edit");
  assert.equal(toolVerb("write"), "Write");
  assert.equal(toolVerb("grep"), "Search");
  assert.equal(toolVerb("glob"), "Search");
  assert.equal(toolVerb("web_fetch"), "Web");
  assert.equal(toolVerb("mcp__anode_seat_status"), "Tool");
  assert.equal(toolVerb("thread_read_all"), "Read");
  assert.equal(toolVerb("spreadsheet"), "Tool");
});
