import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

// The protocol behavior is exercised with a MockWebSocket in contract.test.ts.
test("App wires automatic reconnect to the same bootstrap as first connect", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /onReconnect:\s*connectAndBootstrap/);
  assert.match(
    app,
    /async function connectAndBootstrap\(\)\s*\{[\s\S]*?const boot = bootstrapSessionSubscription\(client,[\s\S]*?await boot;[\s\S]*?setTimelineEnabled\(true\);[\s\S]*?await features;/,
  );
});
