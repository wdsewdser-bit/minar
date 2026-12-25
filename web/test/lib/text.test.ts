import assert from "node:assert/strict";
import { test } from "node:test";
import { serverText } from "../../src/i18n/serverText.ts";
import { resolveTheme } from "../../src/lib/prefs.ts";
import { providerReason } from "../../src/lib/text.ts";

test("the page shows what the server says, and of an old text in two languages the English half", () => {
  assert.equal(serverText("The key is not valid (HTTP 401)"), "The key is not valid (HTTP 401)");
  assert.equal(serverText("没有可回退的内容 / Nothing to revert."), "Nothing to revert.");
  assert.equal(
    serverText(
      "可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn",
    ),
    "Reachable; conversation permission unverified until an actual turn",
    "the separator may follow Chinese punctuation",
  );
  assert.equal(
    serverText(
      "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.",
    ),
    "Check provider login and key configuration.",
  );
  assert.equal(serverText("电脑登录 / 手机配对"), "电脑登录 / 手机配对");
  assert.equal(serverText("session.revert: path a / b"), "session.revert: path a / b");
});

test("the reason of a provider is shown as the server says it", () => {
  const reason = "ChatGPT login required; no other account/provider fallback";
  assert.equal(providerReason(reason, false), reason);
  assert.equal(providerReason("可连通 / Reachable", true), "Reachable");
});

test("the theme of the system decides only when no theme was chosen", () => {
  assert.equal(resolveTheme("system", true), "light");
  assert.equal(resolveTheme("dark", true), "dark");
});
