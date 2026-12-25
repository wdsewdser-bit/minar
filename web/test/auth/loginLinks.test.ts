import assert from "node:assert/strict";
import { test } from "node:test";
import { AuthGeneration, requireCookie } from "../../src/features/auth/authGeneration.ts";
import { parsePairFragment, watchLoginFragments } from "../../src/features/auth/pairing.ts";
import { fetchAuthSession, pairConsume } from "../../src/rpc/auth.ts";
import { connectedClient } from "../helpers/connectedClient.ts";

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

test("an expired link opened in the page keeps exactly one connection", async () => {
  const { watchLoginFragments } = await import("../../src/features/auth/pairing.ts");
  for (const hash of ["#p=01234567", "#local=" + "a".repeat(64)]) {
    const { client, ws, sockets } = await connectedClient({ log_epoch: "e1" });
    const before = sockets.length;
    await client.connect();
    assert.equal(sockets.length, before);
    const location = { hash: "", pathname: "/", search: "" };
    const handlers = new Set<() => void>();
    const target = {
      location,
      history: {
        replaceState() {
          location.hash = "";
        },
      },
      addEventListener(_n: string, f: () => void) {
        handlers.add(f);
      },
      removeEventListener(_n: string, f: () => void) {
        handlers.delete(f);
      },
    };
    let recoveries = 0;
    const watcher = watchLoginFragments(
      target as unknown as Window,
      async () => false,
      async () => {
        recoveries++;
        if (!client.isConnected) await client.connect();
        return true;
      },
    );
    await watcher.initial;
    location.hash = hash;
    for (const f of handlers) f();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(recoveries, 1);
    assert.equal(sockets.length, before);
    assert.equal(client.isConnected, true);
    assert.equal(ws.readyState, 1);
    watcher.dispose();
    client.disconnect();
  }
});

test("a scanned link is used at once and leaves the address bar before the request", async () => {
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

test("a link leaves the address bar also when it fails, and a damaged one does no harm", async () => {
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

test("a phone is told to scan, and the secret never travels in the address", async () => {
  const original = globalThis.fetch;
  const requests: Array<{ url: string; body: unknown }> = [];
  try {
    globalThis.fetch = async (input, init) => {
      requests.push({ url: String(input), body: JSON.parse(String(init?.body)) });
      assert.equal(init?.method, "POST");
      assert.equal(init?.credentials, "same-origin");
      return new Response(JSON.stringify({ error: { message: "MASTER_KEY_LOOPBACK_ONLY" } }), { status: 401 });
    };
    await assert.rejects(
      pairConsume("a".repeat(64)),
      /The master key works only on the computer itself\. On the phone, scan the QR code that the computer shows/,
    );
    globalThis.fetch = async (input, init) => {
      requests.push({ url: String(input), body: JSON.parse(String(init?.body)) });
      return new Response("{}", { status: 200 });
    };
    await pairConsume("b".repeat(64), "web", "", true);
    assert.equal(requests[1].url, "/auth/local/consume");
    assert.deepEqual(requests[1].body, { token: "b".repeat(64) });
    globalThis.fetch = async () => new Response("not JSON", { status: 401 });
    await assert.rejects(
      pairConsume("secret", "web", "", true),
      /This sign-in link has expired or was used already\. Restart the service, or sign in with the master key/,
    );
  } finally {
    globalThis.fetch = original;
  }
});

test("a late check of an old cookie does not undo a pairing, and a missing cookie is told", () => {
  const auth = new AuthGeneration();
  const probe = auth.current();
  const attempt = auth.begin();
  assert.equal(auth.isCurrent(probe), false);
  assert.equal(auth.isCurrent(attempt), true);
  const duringPair = auth.current();
  auth.begin();
  assert.equal(auth.isCurrent(duringPair), false);
  assert.throws(() => requireCookie(null), /login cookie/);
  assert.deepEqual(requireCookie({ device_id: "d" }), { device_id: "d" });
});

test("a wrong code says what to do and the next one works", async () => {
  const original = globalThis.fetch;
  try {
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ error: { message: "UNAUTHENTICATED" } }), { status: 401 });
    await assert.rejects(
      pairConsume("01234567"),
      /This pairing code is wrong, was used already or has expired\. Create a new one on a computer that is signed in/,
    );
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ device_id: "paired", scopes: ["read"] }), { status: 200 });
    assert.equal((await pairConsume("ABCDEFGH")).device_id, "paired");
  } finally {
    globalThis.fetch = original;
  }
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
