import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import test from "node:test";

// 服务端 CSP 为 script-src 'self'，首页不得有内联脚本 / Server CSP is script-src 'self': no inline scripts in index.html.
test("index.html has no inline script and loads theme-init.js", () => {
  const html = readFileSync(new URL("../../index.html", import.meta.url), "utf8");
  const tags = html.match(/<script\b[^>]*>/g) ?? [];
  assert.ok(tags.length > 0);
  for (const tag of tags) assert.match(tag, /\ssrc=/, `inline script blocked by CSP: ${tag}`);
  assert.ok(html.includes('src="/theme-init.js"'));
  assert.ok(existsSync(new URL("../../public/theme-init.js", import.meta.url)));
});
