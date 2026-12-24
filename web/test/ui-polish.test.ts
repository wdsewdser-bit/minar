import assert from "node:assert/strict";
import test from "node:test";
import { groupLocalBrowsers } from "../src/features/auth/pairing.ts";
import type { DeviceRow } from "../src/rpc/wire.ts";

test("old Local browser records collapse by last use, without deleting or hiding other devices", () => {
  const rows: DeviceRow[] = [
    { id: "old", label: "Local browser", scopes: [], created_at_ms: 10 },
    { id: "recent", label: "Local browser", scopes: [], created_at_ms: 5, last_seen_ms: 30 },
    { id: "revoked", label: "Local browser", scopes: [], created_at_ms: 20, revoked_at_ms: 25 },
    { id: "phone", label: "Phone", scopes: [], created_at_ms: 40 },
  ];
  const groups = groupLocalBrowsers(rows);
  assert.deepEqual(
    groups.visible.map((d) => d.id),
    ["recent", "phone"],
  );
  assert.deepEqual(
    groups.older.map((d) => d.id),
    ["revoked", "old"],
  );
  assert.equal(rows.length, 4);
  assert.deepEqual(groupLocalBrowsers([]), { visible: [], older: [] });
  assert.equal(groupLocalBrowsers([rows[0]]).older.length, 0);
});
