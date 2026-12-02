import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { squashInfo, squashLabel } from "../src/squashCore.ts";

const text = "已完成微事务 [#19174~#22031]:\n- 操作说明 (Rationale): x\n# not a heading";

test("识别 rewind_squash 系统摘要并生成折叠标题", () => {
  const info = squashInfo({ role: "system", message_id: "squash_19174_22031", text });
  assert.deepEqual(info, { from: "19174", through: "22031", steps: 2858 });
  assert.equal(squashLabel(info!), "已折叠 #19174~#22031 的 2858 步操作");
});

test("非系统或普通系统消息不折叠；仅 id 匹配时仍折叠", () => {
  assert.equal(squashInfo({ role: "assistant", text }), undefined);
  assert.equal(squashInfo({ role: "system", message_id: "m1", text: "hello" }), undefined);
  const byId = squashInfo({ role: "system", message_id: "squash_1_2", text: "[ref:abc]" });
  assert.equal(squashLabel(byId!), "已折叠 #1~#2 的 2 步操作");
  assert.equal(squashLabel(squashInfo({ role: "system", message_id: "squash_x", text: "" })!), "已折叠 #?~#? 的操作");
});

test("摘要消息走默认折叠的 <pre>，不走 Markdown", () => {
  const src = readFileSync(new URL("../src/Messages.tsx", import.meta.url), "utf8");
  const i = src.indexOf("squashInfo(m())");
  assert.ok(i > 0);
  const block = src.slice(i, src.indexOf("</Show>", i));
  assert.match(block, /fallback=\{<div class="msg-body"><Markdown/);
  const body = block.slice(block.indexOf("{(info)"));
  assert.ok(body.includes("<details") && body.includes("<pre class=\"fold-body\">"));
  assert.ok(!body.includes("<Markdown"));
  assert.ok(!/<details[^>]*\sopen(?!=)/.test(body), "must not be open by default");
});
