import assert from "node:assert/strict";
import test from "node:test";
import {
  classifyAwayEvent,
  evaluateAwayNotification,
  formatDocumentTitle,
  nextUnreadCount,
} from "../../src/app/awayNotify.ts";
import { notifyPref, setNotifyPref } from "../../src/lib/prefs.ts";
import type { DurableEvent } from "../../src/types.ts";

function evt(gseq: number, streamId: string, type: string, data: Record<string, unknown> = {}): DurableEvent {
  return {
    event_id: `evt-${gseq}`,
    stream_id: streamId,
    seq: String(gseq),
    gseq: String(gseq),
    type,
    event_version: 1,
    at_ms: 1000 + gseq,
    data,
  };
}

test("away notification evaluates completed, failed, permission and quota events when hidden", () => {
  const completed = evaluateAwayNotification({
    event: evt(1, "s1", "run.finished", { status: "succeeded" }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "代码重构会话",
  });
  assert.deepEqual(completed, {
    sessionId: "s1",
    kind: "completed",
    countUnread: true,
    shouldNotify: true,
    title: "代码重构会话",
    body: "回合已完成，点击查看结果",
  });

  const failed = evaluateAwayNotification({
    event: evt(2, "s1", "run.finished", { status: "failed", reason: "网络超时" }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "代码重构会话",
  });
  assert.equal(failed?.kind, "failed");
  assert.equal(failed?.shouldNotify, true);
  assert.equal(failed?.body, "回合出错：网络超时");

  const permission = evaluateAwayNotification({
    event: evt(3, "s2", "permission.requested", { permission_id: "p1", action: "bash" }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "",
  });
  assert.equal(permission?.kind, "permission");
  assert.equal(permission?.title, "Minar 会话");
  assert.equal(permission?.body, "需要确认权限：bash");

  const message = "订阅额度提醒：5 小时额度已用 90.1%，已安排收尾，重置后将自动唤醒。";
  const quota = evaluateAwayNotification({
    event: evt(4, "s1", "provider.warning", { code: "QUOTA_HIGH", message }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
  });
  assert.equal(quota?.shouldNotify, true);
  assert.equal(quota?.body, message);
});

test("cancelled, global and non-terminal events do not notify or increment unread", () => {
  assert.equal(classifyAwayEvent(evt(1, "s1", "run.finished", { status: "cancelled" })), null);
  assert.equal(classifyAwayEvent(evt(2, "global", "run.finished", { status: "succeeded" })), null);
  assert.equal(classifyAwayEvent(evt(3, "s1", "message.started", { role: "assistant" })), null);
  assert.equal(classifyAwayEvent(evt(4, "s1", "provider.warning", { code: "PROVIDER_RETRYING" })), null);
});

test("visible page suppresses unread and notification; disabled or denied suppresses notification only", () => {
  const visible = evaluateAwayNotification({
    event: evt(1, "s1", "run.finished", { status: "succeeded" }),
    hidden: false,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "测试会话",
  });
  assert.equal(visible?.countUnread, false);
  assert.equal(visible?.shouldNotify, false);

  const switchOff = evaluateAwayNotification({
    event: evt(2, "s1", "run.finished", { status: "succeeded" }),
    hidden: true,
    notifyEnabled: false,
    permission: "granted",
    sessionTitle: "测试会话",
  });
  assert.equal(switchOff?.countUnread, true);
  assert.equal(switchOff?.shouldNotify, false);

  const denied = evaluateAwayNotification({
    event: evt(3, "s1", "permission.requested", { action: "write_file" }),
    hidden: true,
    notifyEnabled: true,
    permission: "denied",
    sessionTitle: "测试会话",
  });
  assert.equal(denied?.countUnread, true);
  assert.equal(denied?.shouldNotify, false);
});

test("unread count accumulates while hidden, resets on visible, and formats title cleanly", () => {
  const d1 = evaluateAwayNotification({
    event: evt(1, "s1", "run.finished", { status: "succeeded" }),
    hidden: true,
    notifyEnabled: false,
    permission: "default",
    sessionTitle: "会话 A",
  });
  let unread = nextUnreadCount(0, { hidden: true, decision: d1 });
  assert.equal(unread, 1);
  assert.equal(formatDocumentTitle("Harness", unread), "(1) Harness");

  unread = nextUnreadCount(unread, { hidden: true, decision: d1 });
  assert.equal(unread, 2);
  assert.equal(formatDocumentTitle("(1) Harness", unread), "(2) Harness");

  unread = nextUnreadCount(unread, { hidden: false, decision: null });
  assert.equal(unread, 0);
  assert.equal(formatDocumentTitle("(2) Harness", unread), "Harness");
});

test("notifyPref defaults to false and persists changes to localStorage", () => {
  assert.equal(notifyPref(), false);
  const store = new Map<string, string>();
  const prev = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v);
      },
    },
  });
  try {
    setNotifyPref(true);
    assert.equal(notifyPref(), true);
    assert.equal(store.get("minar.notify"), "true");
    setNotifyPref(false);
    assert.equal(notifyPref(), false);
    assert.equal(store.get("minar.notify"), "false");
  } finally {
    if (prev) Object.defineProperty(globalThis, "localStorage", prev);
    else delete (globalThis as { localStorage?: unknown }).localStorage;
  }
});
