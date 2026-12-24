import assert from "node:assert/strict";
import { after, type TestContext, test } from "node:test";
import { findAll, mountable, mountWith, textOf } from "./mountNodes.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: mountable(),
  resolve: { conditions: ["browser"] },
  ssr: { resolve: { conditions: ["browser"], externalConditions: ["browser"] }, noExternal: ["solid-js"] },
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { createRoot } = await vite.ssrLoadModule("solid-js");
const { createPoll } = await vite.ssrLoadModule("/src/poll.ts");
const { ChatGptLogin } = await vite.ssrLoadModule("/src/ChatGptLogin.tsx");
const { useAuth } = await vite.ssrLoadModule("/src/hooks/useAuth.ts");
const nodes = await vite.ssrLoadModule("virtual:nodes");

/** A visible tab whose timers the test moves by hand. */
function page(t: TestContext) {
  Object.assign(globalThis, { document: Object.assign(new EventTarget(), { hidden: false }) });
  t.after(() => Reflect.deleteProperty(globalThis, "document"));
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.mock.method(performance, "now", () => Date.now());
  const settle = async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  };
  return {
    settle,
    async pass(ms: number) {
      t.mock.timers.tick(ms);
      await settle();
    },
  };
}

test("a failed request does not end the polling", async (t) => {
  const { pass, settle } = page(t);
  const answers: (() => Promise<string>)[] = [
    async () => "pending",
    () => Promise.reject(new Error("offline")),
    async () => "done",
  ];
  const seen: string[] = [];
  const { poll, dispose } = createRoot((dispose: () => void) => ({
    dispose,
    poll: createPoll({
      load: () => answers.shift()!(),
      apply: (value: string) => {
        seen.push(value);
        return value === "pending" ? 2000 : null;
      },
      failed: (error: Error) => seen.push(error.message),
    }),
  }));
  void poll.refresh();
  await settle();
  await pass(1999);
  assert.deepEqual(seen, ["pending"]);
  await pass(1);
  assert.deepEqual(seen, ["pending", "offline"]);
  await pass(2000);
  assert.deepEqual(seen, ["pending", "offline", "done"]);
  await pass(60_000);
  assert.equal(answers.length, 0, "nothing is asked after the last answer");
  dispose();
});

test("an answer that is no longer wanted is dropped, and nothing runs after the card is gone", async (t) => {
  const { pass, settle } = page(t);
  const waiting: ((value: string) => void)[] = [];
  const seen: string[] = [];
  const { poll, dispose } = createRoot((dispose: () => void) => ({
    dispose,
    poll: createPoll({
      load: () => new Promise<string>((resolve) => waiting.push(resolve)),
      apply: (value: string) => {
        seen.push(value);
        return 2000;
      },
    }),
  }));
  void poll.refresh();
  void poll.refresh();
  waiting[1]("new");
  waiting[0]("old");
  await settle();
  assert.deepEqual(seen, ["new"]);
  await pass(2000);
  assert.equal(waiting.length, 3, "two calls still make one series of requests");
  dispose();
  waiting[2]("late");
  await settle();
  void poll.refresh();
  poll.resume(1);
  await pass(60_000);
  assert.deepEqual([seen.length, waiting.length], [1, 3]);
});

test("a ChatGPT login finishes on the page although one status request failed", async (t) => {
  const { pass, settle } = page(t);
  let state: Record<string, unknown> | Error = { login_state: "idle", accounts: [] };
  const action = async (method: string) => {
    if (method === "chatgpt.add")
      return { verification_url: "https://auth.openai.com/codex/device", user_code: "AB-12" };
    if (state instanceof Error) throw state;
    return state;
  };
  Object.assign(globalThis, { window: { open: () => null } });
  t.after(() => Reflect.deleteProperty(globalThis, "window"));
  const fields = { read: (_: string, value: unknown) => value, edit() {} };
  const { root, dispose } = mountWith(nodes, ChatGptLogin, { action, canManage: true, saving: false, fields });
  const message = () => textOf(findAll(root, (node) => node.props?.role === "status")[0]);
  await settle();
  assert.equal(message(), "尚未登录");

  state = new Error("连接断开");
  const device = findAll(root, (node) => node.tag === "button" && /设备码/.test(textOf(node)))[0];
  device.props.onClick();
  await settle();
  assert.equal(message(), "连接断开");

  state = { login_state: "pending_device", accounts: [] };
  await pass(2000);
  assert.equal(message(), "等待浏览器授权…");
  state = { login_state: "complete", logged_in: true, accounts: [] };
  await pass(2000);
  assert.equal(message(), "ChatGPT 已登录；模型从订阅端点获取。");
  dispose();
});

test("the cookie login is restored as soon as the server answers again", async (t) => {
  const { pass, settle } = page(t);
  Object.assign(globalThis, { window: { location: { hostname: "192.0.2.7" } } });
  t.after(() => Reflect.deleteProperty(globalThis, "window"));
  let asked = 0;
  let answer = (): unknown => {
    throw new TypeError("fetch failed");
  };
  t.mock.method(globalThis, "fetch", async () => {
    asked++;
    return answer();
  });
  let connections = 0;
  const { auth, dispose } = createRoot((dispose: () => void) => ({
    dispose,
    auth: useAuth({
      client: { isConnected: false },
      connectAndBootstrap: async () => {
        connections++;
      },
    }),
  }));
  void auth.restoreLogin();
  await settle();
  answer = () => ({ ok: false, status: 503 });
  await pass(5000);
  assert.deepEqual([asked, connections, auth.authSession()], [2, 0, null]);

  answer = () => ({ ok: true, status: 200, json: async () => ({ device_id: "phone", scopes: ["read"] }) });
  auth.retryRestore();
  await settle();
  assert.deepEqual([asked, connections, auth.authSession()?.device_id], [3, 1, "phone"]);

  auth.retryRestore();
  await pass(60_000);
  assert.equal(asked, 3, "nothing is asked once the server has answered");
  dispose();
});
