import assert from "node:assert/strict";
import { test } from "node:test";
import { button, click, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { ConfirmHost, confirmDialog } = await load("/src/components/ConfirmDialog.tsx");
const { LogoutButton } = await load("/src/features/auth/LogoutButton.tsx");
const { Devices } = await load("/src/features/auth/Devices.tsx");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
const mountHost = (t: { after: (fn: () => void) => void }) => {
  const { root, dispose } = mountWith(nodes, ConfirmHost, {});
  t.after(dispose);
  return root;
};

test("only the confirm button is a yes, and a second question ends the first one with a no", async (t) => {
  const host = mountHost(t);
  const ask = (title: string) => confirmDialog({ title, confirm: "删除" });
  const first = ask("first?");
  const second = ask("second?");
  assert.equal(await first, false);
  assert.match(textOf(host), /second\?/);
  click(button(host, "取消"));
  assert.equal(await second, false);
  assert.equal(textOf(host), "");
  const third = ask("third?");
  click(button(host, "删除"));
  assert.equal(await third, true);
});

test("logging out asks once, names unsaved settings and says why it failed", async (t) => {
  const host = mountHost(t);
  let calls = 0;
  const { root, dispose } = mountWith(nodes, LogoutButton, {
    ready: true,
    unsaved: true,
    onLogout: async () => {
      calls++;
      throw new Error("server busy");
    },
  });
  t.after(dispose);
  click(button(root, "注销这台设备"));
  assert.match(textOf(host), /设置里未保存的改动也会丢弃/);
  click(button(host, "取消"));
  await settle();
  assert.equal(calls, 0);
  click(button(root, "注销这台设备"));
  click(button(host, "确认注销"));
  await settle();
  assert.equal(calls, 1);
  assert.match(textOf(root), /server busy/);
});

test("a paired device is revoked only after a yes", async (t) => {
  const host = mountHost(t);
  const revoked: string[] = [];
  const { root, dispose } = mountWith(nodes, Devices, {
    connected: true,
    canManage: true,
    scopes: [],
    createPair: async () => ({}),
    listDevices: async () => [{ id: "phone-1", label: "Phone", scopes: [], created_at_ms: 1 }],
    revokeDevice: async (id: string) => void revoked.push(id),
    onNotice: () => {},
  });
  t.after(dispose);
  await settle();
  click(button(root, "撤销"));
  assert.match(textOf(host), /撤销设备「Phone」/);
  click(button(host, "取消"));
  await settle();
  assert.deepEqual(revoked, []);
  click(button(root, "撤销"));
  click(button(host, "撤销"));
  await settle();
  assert.deepEqual(revoked, ["phone-1"]);
});
