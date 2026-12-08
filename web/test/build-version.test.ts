import test from "node:test";
import assert from "node:assert/strict";
import { buildWarning, createBuildVersionCheck } from "../src/buildVersion.ts";

test("matching builds are silent; mismatched and unmarked builds warn clearly", () => {
  assert.equal(buildWarning("abc", "abc"), "");
  assert.equal(buildWarning("dev", "abc"), "", "dev server page is never the backend build");
  assert.match(buildWarning("abc", "def"), /版本不一致/);
  assert.match(buildWarning("abc", undefined), /无法核对/);
  assert.match(buildWarning("abc-dirty", "abc-dirty"), /未提交/);
});

test("reconnect discovers the deployed build, even if the initial check responds last", async () => {
  const requests: { signal: AbortSignal; resolve: (response: Response) => void }[] = [];
  const warnings: string[] = [];
  const check = createBuildVersionCheck("abc", warning => warnings.push(warning), (url, opts) => {
    assert.equal(url, "/healthz");
    assert.equal(opts?.cache, "no-store");
    return new Promise(resolve => requests.push({ signal: opts!.signal!, resolve }));
  });
  const first = check.check();
  const reconnected = check.check();
  assert.equal(requests[0].signal.aborted, true);
  requests[1].resolve(Response.json({ backend_commit: "def" }));
  await reconnected;
  requests[0].resolve(Response.json({ backend_commit: "abc" }));
  await first;
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /版本不一致.*def/);
  const rolledBack = check.check();
  requests[2].resolve(Response.json({ backend_commit: "abc" }));
  await rolledBack;
  assert.equal(warnings.at(-1), "");
});
