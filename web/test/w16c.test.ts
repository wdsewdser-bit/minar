import assert from "node:assert/strict";
import test from "node:test";
import { parsePairFragment, watchLoginFragments } from "../src/pairingCore.ts";
import { fetchAuthSession, pairConsume } from "../src/rpcCore.ts";
import { flatSource } from "./source.ts";

function browser(hash: string) {
  const listeners = new Map<string, () => void>();
  const location = { hash, pathname: "/", search: "" };
  const target = {
    location,
    history: {
      replaceState() {
        location.hash = "";
      },
    },
    addEventListener(type: string, fn: () => void) {
      listeners.set(type, fn);
    },
    removeEventListener(type: string) {
      listeners.delete(type);
    },
  };
  return { target: target as unknown as Window, location, listeners };
}
test("scan on load and hashchange both consume automatically and clear fragments before POST", async () => {
  const b = browser("#p=ABCD-EFGH");
  const consumed: Array<[string, boolean]> = [];
  const watcher = watchLoginFragments(b.target, async (secret, local) => {
    assert.equal(b.location.hash, "");
    consumed.push([secret, local]);
    return true;
  });
  assert.equal(await watcher.initial, true);
  b.location.hash = "#p=1234-5678";
  b.listeners.get("hashchange")!();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(consumed, [
    ["ABCDEFGH", false],
    ["12345678", false],
  ]);
  watcher.dispose();
  assert.equal(b.listeners.size, 0);
});
test("local fragment is cleared even on failed exchange; malformed fragments do not crash", async () => {
  const b = browser("#local=" + "a".repeat(64));
  const watcher = watchLoginFragments(b.target, async (secret, local) => {
    assert.equal(b.location.hash, "");
    assert.equal(secret.length, 64);
    assert.equal(local, true);
    throw new Error("expired");
  });
  assert.equal(await watcher.initial, false);
  watcher.dispose();
  assert.equal(parsePairFragment("#p=%ZZ"), null);
  const malformed = watchLoginFragments(browser("#local=bad").target, async () => assert.fail());
  assert.equal(await malformed.initial, false);
  malformed.dispose();
});
test("phone master-key errors tell the user to scan; local exchange uses separate POST without URL secrets", async () => {
  const original = globalThis.fetch;
  const requests: Array<{ url: string; body: unknown }> = [];
  try {
    globalThis.fetch = async (input, init) => {
      requests.push({ url: String(input), body: JSON.parse(String(init?.body)) });
      assert.equal(init?.method, "POST");
      assert.equal(init?.credentials, "same-origin");
      return new Response(JSON.stringify({ error: { message: "MASTER_KEY_LOOPBACK_ONLY" } }), { status: 401 });
    };
    await assert.rejects(pairConsume("a".repeat(64)), /主密钥只能在电脑本机使用，手机请扫电脑上的配对二维码/);
    globalThis.fetch = async (input, init) => {
      requests.push({ url: String(input), body: JSON.parse(String(init?.body)) });
      return new Response("{}", { status: 200 });
    };
    await pairConsume("b".repeat(64), "web", "", true);
    assert.equal(requests[1].url, "/auth/local/consume");
    assert.deepEqual(requests[1].body, { token: "b".repeat(64) });
    globalThis.fetch = async () => new Response("not JSON", { status: 401 });
    await assert.rejects(pairConsume("secret", "web", "", true), /链接已过期或已使用/);
  } finally {
    globalThis.fetch = original;
  }
});
test("unpaired and offline UI gates actions and prominently exposes pairing and QR", () => {
  const app = flatSource("App.tsx");
  const devices = flatSource("Devices.tsx");
  const css = flatSource("styles.css");
  // 设置区仍随连接禁用；侧栏只在未登录时禁用，断线时已加载的会话照样能翻（第三轮界面）。
  assert.equal(app.split('<fieldset class="auth-controls" disabled={!ready()}').length - 1, 1);
  assert.ok(app.includes('<fieldset class="auth-controls" disabled={!authSession()} data-region="sidebar"'));
  assert.ok(app.includes("连接到 Minar"));
  assert.ok(app.includes("watchLoginFragments(window, pairWith, async () =>"));
  assert.ok(app.includes('setPairError("链接已失效'));
  assert.ok(app.includes("return restoreCookie()"));
  assert.ok(!app.includes("if (!authSession()) return;"));
  assert.ok(devices.includes('if (!info?.phone_entry_ready || !info.pair_url) return ""'));
  assert.match(devices, /手机入口未就绪：未开启 LAN/);
  assert.match(app, /role="alert"/);
  assert.doesNotMatch(devices, /untrack\(handleCreate\)|void handleCreate\(\)/);
  assert.match(devices, /onClick=\{handleCreate\}/);
  assert.ok(css.includes("font-size: clamp(32px, 7vw, 48px)"));
});

for (const local of [false, true]) {
  for (const cookie of [false, true]) {
    test(`stale ${local ? "local" : "pair"} fragment with ${cookie ? "valid" : "no"} cookie restores login or shows expired pairing`, async () => {
      const original = globalThis.fetch;
      const b = browser(local ? "#local=" + "a".repeat(64) : "#p=ABCDEFGH");
      const requests: string[] = [];
      let loggedIn = false;
      let notice = "";
      let connected = 0;
      globalThis.fetch = async (input) => {
        requests.push(String(input));
        assert.equal(b.location.hash, "");
        if (String(input) === "/auth/session" && cookie) {
          return new Response(JSON.stringify({ device_id: "existing", scopes: ["read"] }));
        }
        return new Response("{}", { status: 401 });
      };
      try {
        const watcher = watchLoginFragments(
          b.target,
          async (secret, isLocal) => {
            try {
              await pairConsume(secret, "phone", "", isLocal);
              return true;
            } catch {
              return false;
            }
          },
          async () => {
            notice = "链接已失效 / Link expired or already used";
            loggedIn = !!(await fetchAuthSession());
            if (loggedIn) connected++;
            return loggedIn;
          },
        );
        assert.equal(await watcher.initial, cookie);
        assert.equal(loggedIn, cookie);
        assert.equal(connected, cookie ? 1 : 0);
        assert.match(notice, /链接已失效/);
        assert.deepEqual(requests, [local ? "/auth/local/consume" : "/auth/pair/consume", "/auth/session"]);
        watcher.dispose();
      } finally {
        globalThis.fetch = original;
      }
    });
  }
}
