import assert from "node:assert/strict";
import { test } from "node:test";

// A page reads its language once, when it loads.
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: (name: string) => (name === "minar.language" ? "zh" : null) },
});
const { oneLanguage, providerReason } = await import("../../src/lib/text.ts");

test("of a text in two languages the Chinese page shows the Chinese half", () => {
  assert.equal(oneLanguage("没有可回退的内容 / Nothing to revert."), "没有可回退的内容");
  assert.equal(
    oneLanguage(
      "可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn",
    ),
    "可连通，对话权限未验证（首次真实对话后更新）",
  );
  assert.equal(
    oneLanguage(
      "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.",
    ),
    "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置",
  );
});

test("the Chinese page sums up a reason that the server gives only in English", () => {
  const reason = "ChatGPT login required; no other account/provider fallback";
  assert.equal(providerReason(reason, false), "需要先登录，登录后重新检测");
  assert.equal(providerReason("可连通", true), "可连通");
  assert.equal(providerReason("HTTP 200", true), "可用");
});
