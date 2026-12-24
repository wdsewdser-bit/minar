import assert from "node:assert/strict";
import { test } from "node:test";
import { towerAutoLoad } from "../../src/features/ledger/towerAutoLoad.ts";

test("a failed read of the ledger is not repeated until the session or the connection changes", () => {
  const conn = {};
  const base = {
    open: true,
    ready: true,
    sessionId: "a",
    loadedSessionId: undefined as string | undefined,
    connection: conn,
  };
  assert.equal(towerAutoLoad(base), true);
  assert.equal(towerAutoLoad({ ...base, failed: { sessionId: "a", connection: conn } }), false);
  assert.equal(towerAutoLoad({ ...base, sessionId: "b", failed: { sessionId: "a", connection: conn } }), true);
  assert.equal(towerAutoLoad({ ...base, connection: {}, failed: { sessionId: "a", connection: conn } }), true);
  assert.equal(towerAutoLoad({ ...base, loadedSessionId: "a" }), false);
  assert.equal(towerAutoLoad({ ...base, open: false }), false);
  assert.equal(towerAutoLoad({ ...base, ready: false }), false);
  assert.equal(towerAutoLoad({ ...base, sessionId: undefined }), false);
});
