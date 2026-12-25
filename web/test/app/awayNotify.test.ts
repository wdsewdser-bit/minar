import assert from "node:assert/strict";
import test from "node:test";
import {
  classifyAwayEvent,
  evaluateAwayNotification,
  formatDocumentTitle,
  nextUnreadCount,
} from "../../src/app/awayNotify.ts";
import { notifyPref, setNotifyPref } from "../../src/lib/prefs.ts";
import { streamEvent } from "../helpers/events.ts";

test("away notification evaluates completed, failed, permission and quota events when hidden", () => {
  const completed = evaluateAwayNotification({
    event: streamEvent(1, "s1", "run.finished", { status: "succeeded" }),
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
    body: "The turn is done. Click to see the result",
  });

  const failed = evaluateAwayNotification({
    event: streamEvent(2, "s1", "run.finished", { status: "failed", reason: "network timeout" }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "代码重构会话",
  });
  assert.equal(failed?.kind, "failed");
  assert.equal(failed?.shouldNotify, true);
  assert.equal(failed?.body, "The turn failed: network timeout");

  const permission = evaluateAwayNotification({
    event: streamEvent(3, "s2", "permission.requested", { permission_id: "p1", action: "bash" }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "",
  });
  assert.equal(permission?.kind, "permission");
  assert.equal(permission?.title, "Minar session");
  assert.equal(permission?.body, "Needs your permission: bash");

  const message = "Subscription: 5-hour quota 90.1% used; the work wraps up now and wakes by itself after the reset.";
  const quota = evaluateAwayNotification({
    event: streamEvent(4, "s1", "provider.warning", { code: "QUOTA_HIGH", message }),
    hidden: true,
    notifyEnabled: true,
    permission: "granted",
  });
  assert.equal(quota?.shouldNotify, true);
  assert.equal(quota?.body, message);
});

test("cancelled, global and non-terminal events do not notify or increment unread", () => {
  assert.equal(classifyAwayEvent(streamEvent(1, "s1", "run.finished", { status: "cancelled" })), null);
  assert.equal(
    classifyAwayEvent(streamEvent(1, "s1", "run.finished", { status: "failed", retry_at_ms: 2 })),
    null,
    "the session tries it again without the user",
  );
  assert.equal(classifyAwayEvent(streamEvent(2, "global", "run.finished", { status: "succeeded" })), null);
  assert.equal(classifyAwayEvent(streamEvent(3, "s1", "message.finalized", { role: "assistant" })), null);
  assert.equal(classifyAwayEvent(streamEvent(4, "s1", "provider.warning", { code: "PROVIDER_RETRYING" })), null);
});

test("visible page suppresses unread and notification; disabled or denied suppresses notification only", () => {
  const visible = evaluateAwayNotification({
    event: streamEvent(1, "s1", "run.finished", { status: "succeeded" }),
    hidden: false,
    notifyEnabled: true,
    permission: "granted",
    sessionTitle: "测试会话",
  });
  assert.equal(visible?.countUnread, false);
  assert.equal(visible?.shouldNotify, false);

  const switchOff = evaluateAwayNotification({
    event: streamEvent(2, "s1", "run.finished", { status: "succeeded" }),
    hidden: true,
    notifyEnabled: false,
    permission: "granted",
    sessionTitle: "测试会话",
  });
  assert.equal(switchOff?.countUnread, true);
  assert.equal(switchOff?.shouldNotify, false);

  const denied = evaluateAwayNotification({
    event: streamEvent(3, "s1", "permission.requested", { action: "write_file" }),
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
    event: streamEvent(1, "s1", "run.finished", { status: "succeeded" }),
    hidden: true,
    notifyEnabled: false,
    permission: "default",
    sessionTitle: "Session A",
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
