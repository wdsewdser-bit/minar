import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { groupLocalBrowsers, type DeviceRow } from "../src/pairingCore.ts";

const source = (name: string) => readFileSync(new URL("../src/" + name, import.meta.url), "utf8");

test("old Local browser records collapse by last use, without deleting or hiding other devices", () => {
  const rows: DeviceRow[] = [
    { id: "old", label: "Local browser", scopes: [], created_at_ms: 10 },
    { id: "recent", label: "Local browser", scopes: [], created_at_ms: 5, last_seen_ms: 30 },
    { id: "revoked", label: "Local browser", scopes: [], created_at_ms: 20, revoked_at_ms: 25 },
    { id: "phone", label: "Phone", scopes: [], created_at_ms: 40 },
  ];
  const groups = groupLocalBrowsers(rows);
  assert.deepEqual(groups.visible.map((d) => d.id), ["recent", "phone"]);
  assert.deepEqual(groups.older.map((d) => d.id), ["revoked", "old"]);
  assert.equal(rows.length, 4);
  assert.deepEqual(groupLocalBrowsers([]), { visible: [], older: [] });
  assert.equal(groupLocalBrowsers([rows[0]]).older.length, 0);
});

test("logout uses the shared confirmation dialog and lives under device settings", () => {
  const sidebar = source("Sidebar.tsx");
  // 2026-12 改版：注销从侧栏底部搬到「设置 › 设备与配对」，不再需要分隔线。
  assert.match(source("App.tsx"), /logout=\{authSession\(\) \? <LogoutButton /);
  assert.match(source("Settings.tsx"), /props\.section === "devices"[\s\S]*?<Show when=\{props\.logout\}>[\s\S]*?\{props\.logout\}/);
  assert.ok(sidebar.includes("onClick={openLogout}") || sidebar.includes("onClick={() => setConfirmLogout(true)}"));
  assert.match(sidebar, /<Dialog title="确认注销？"/);
  assert.match(sidebar, /await props\.onLogout\(\);\s*setConfirmLogout\(false\)/);
  assert.ok(!sidebar.includes("onClick={props.onLogout}"));
});

test("thinking summary is a setting label and auto discovery explains saving", () => {
  assert.ok(source("App.tsx").includes(" · 思考：${"));
  assert.match(source("DecisionSettings.tsx"), /开启并保存后，会话的档位或思考选择器里会出现“自动”项/);
  assert.match(source("Devices.tsx"), /最近使用：/);
});
