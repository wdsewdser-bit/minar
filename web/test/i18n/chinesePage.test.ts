import "../helpers/chinese.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { quotaWarningPlan } from "../../src/features/usage/quotaWarning.ts";
import { serverText } from "../../src/i18n/serverText.ts";
import { explainError } from "../../src/lib/errors.ts";
import { providerReason } from "../../src/lib/text.ts";
import { mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { NotificationItem } = await load("/src/features/timeline/NotificationItem.tsx");

test("the Chinese page translates what the server says, with its values", () => {
  assert.equal(serverText("Signed in"), "已登录");
  assert.equal(serverText("The provider has an error (HTTP 418)"), "上游错误 (HTTP 418)");
  assert.equal(
    serverText("The main provider a is not available; b answers this turn with c"),
    "主供应商 a 检测不可用，本回合由备用 b / c 回答",
  );
  assert.equal(
    serverText("Subagent a (look around) failed: Timed out: 5 s"),
    "子代理 a（look around）执行失败：超时：5 s",
  );
});

test("texts that the server joins are translated one by one", () => {
  assert.equal(serverText("12 found (list cut short), skipped files: 3"), "命中 12 处（已截断）（跳过 3 个文件）");
  assert.equal(
    serverText("Background process web ended, status: failed, exit code 1."),
    "后台守护命令 web 已结束，状态：执行失败，退出码 1。",
  );
  const quota = "Subscription: 5-hour quota 90.1% used; the work wraps up now and wakes by itself after the reset.";
  assert.equal(serverText(quota), "订阅额度提醒：5 小时额度已用 90.1%；已安排收尾，重置后将自动唤醒。");
  assert.equal(quotaWarningPlan(quota), "已安排收尾，重置后将自动唤醒。");
  assert.equal(
    serverText("Main session: a/b cannot use the thinking level max here"),
    "主会话：a/b 不支持普通模式档位 max",
  );
  const branch = "Subscription: a direct branch: weekly quota 90.0% used.";
  assert.equal(serverText(branch), "订阅额度提醒：一个直属分支：周额度已用 90.0%。");
});

test("the Chinese page leaves alone what it does not know, and old texts keep their Chinese half", () => {
  for (const text of ["", "mid-stream reset", "a; b", "可连通", "电脑登录 / 手机配对"])
    assert.equal(serverText(text), text);
  assert.equal(serverText("没有可回退的内容 / Nothing to revert."), "没有可回退的内容");
  assert.equal(
    serverText(
      "可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn",
    ),
    "可连通，对话权限未验证（首次真实对话后更新）",
  );
  assert.equal(
    serverText(
      "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.",
    ),
    "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置",
  );
});

test("a notice card is in Chinese, also when one message brings the notices of several jobs", () => {
  const card = (msg: object) => {
    const { root, dispose } = mountWith(nodes, NotificationItem, { msg, onLoadFull() {} });
    const shown = textOf(root);
    dispose();
    return shown;
  };
  const ended = "Background process web ended, status: failed, exit code 1.";
  const failed = "Subagent a (look around) failed: Timed out: 5 s";
  assert.equal(card({ text: ended }), "系统通知后台守护命令 web 已结束，状态：执行失败，退出码 1。");
  assert.equal(
    card({ text: `${ended}\n${failed}`, notification: { jobs: [{ summary: ended }, { summary: failed }] } }),
    "系统通知后台守护命令 web 已结束，状态：执行失败，退出码 1。 · 子代理 a（look around）执行失败：超时：5 s",
  );
});

test("an error is explained in Chinese, by the page or in the words of the server", () => {
  assert.equal(explainError("transport error: AGY_TIMEOUT: no output"), "AGY 响应超时，回合已失败，可以重试");
  assert.equal(explainError(new Error("The call timed out")), "调用超时");
});

test("the Chinese page sums up a reason that the server gives only in English", () => {
  const reason = "ChatGPT login required; no other account/provider fallback";
  assert.equal(providerReason(reason, false), "需要先登录，登录后重新检测");
  assert.equal(
    providerReason("Signed in to ChatGPT; the models come from the subscription", true),
    "ChatGPT 已登录，模型已从订阅端点获取",
  );
  assert.equal(providerReason("HTTP 200", true), "可用");
});
