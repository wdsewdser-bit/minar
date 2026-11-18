import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

// 首次加载拉供应商失败（断线中）时，只有重连刷新能补回 / Only a reconnect refetch recovers providers lost during bootstrap.
test("reconnect refetches providers and tiers, not only the session directory", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const i = app.indexOf("if (connectedBefore)");
  assert.ok(i > 0, "reconnect branch exists");
  const branch = app.slice(i, app.indexOf("\n", i));
  assert.match(branch, /refreshSessionDirectory\(\)/);
  assert.match(branch, /refreshProviders/);
});
