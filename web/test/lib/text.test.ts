import assert from "node:assert/strict";
import { test } from "node:test";
import { resolveTheme } from "../../src/lib/prefs.ts";
import { zhOnly, zhReason } from "../../src/lib/text.ts";

test("a separator after Chinese punctuation and a reason in English only are handled", () => {
  assert.equal(
    zhOnly(
      "可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn",
    ),
    "可连通，对话权限未验证（首次真实对话后更新）",
  );
  assert.equal(
    zhReason("ChatGPT login required; no other account/provider fallback", false),
    "需要先登录，登录后重新检测",
  );
  assert.equal(zhReason("可连通", true), "可连通");
});

test("the English half goes away, Chinese pairs and the raw text stay", () => {
  assert.equal(zhOnly("没有可回退的内容 / Nothing to revert."), "没有可回退的内容");
  assert.equal(
    zhOnly(
      "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.",
    ),
    "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置",
  );
  assert.equal(zhOnly("电脑登录 / 手机配对"), "电脑登录 / 手机配对");
  assert.equal(zhOnly("session.revert: path a / b"), "session.revert: path a / b");
  assert.equal(resolveTheme("system", true), "light");
  assert.equal(resolveTheme("dark", true), "dark");
});
