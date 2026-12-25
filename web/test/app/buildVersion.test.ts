import assert from "node:assert/strict";
import test from "node:test";
import {
  buildWarning,
  claimBuildReload,
  confirmBuildLoaded,
  createBuildVersionCheck,
  reloadTarget,
  watchBuildVisibility,
} from "../../src/app/buildVersion.ts";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";

test("matching builds are silent; mismatched and unmarked builds warn clearly", () => {
  assert.equal(buildWarning("abc", "abc"), "");
  assert.equal(buildWarning("dev", "abc"), "", "dev server page is never the backend build");
  assert.match(buildWarning("abc", "def"), /This page is .*, but the server is .*\. Reload the page/);
  assert.match(buildWarning("abc", undefined), /The version of this page cannot be checked\. Reload it to be sure/);
  assert.match(
    buildWarning("abc-dirty", "abc-dirty"),
    /The page or the server has changes that are not committed, so their versions cannot be compared/,
  );
});

test("reconnect discovers the deployed build, even if the initial check responds last", async () => {
  const requests: { signal: AbortSignal; resolve: (response: Response) => void }[] = [];
  const warnings: string[] = [];
  const check = createBuildVersionCheck(
    "abc",
    (warning) => warnings.push(warning),
    (url, opts) => {
      assert.equal(url, "/healthz");
      assert.equal(opts?.cache, "no-store");
      return new Promise((resolve) => requests.push({ signal: opts!.signal!, resolve }));
    },
  );
  const first = check.check();
  const reconnected = check.check();
  assert.equal(requests[0].signal.aborted, true);
  requests[1].resolve(Response.json({ backend_commit: "def" }));
  await reconnected;
  requests[0].resolve(Response.json({ backend_commit: "abc" }));
  await first;
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /This page is abc, but the server is def\. Reload the page/);
  const rolledBack = check.check();
  requests[2].resolve(Response.json({ backend_commit: "abc" }));
  await rolledBack;
  assert.equal(warnings.at(-1), "");
});

const oldCommit = "a".repeat(40);
const newCommit = "b".repeat(40);

test("auto reload requires a verified clean mismatch, not just a warning", async () => {
  let backend: unknown = newCommit;
  const results: [string, string | undefined][] = [];
  const check = createBuildVersionCheck(
    oldCommit,
    (warning, target) => results.push([warning, target]),
    async () => Response.json({ backend_commit: backend }),
  );
  await check.check();
  assert.match(results.at(-1)?.[0] ?? "", /This page is .*, but the server is .*\. Reload the page/);
  assert.equal(results.at(-1)?.[1], newCommit);
  for (const value of [oldCommit, undefined, "unknown", newCommit + "-dirty", "not-a-commit"]) {
    backend = value;
    await check.check();
    assert.equal(results.at(-1)?.[1], undefined, String(value));
  }
  assert.equal(reloadTarget(oldCommit + "-dirty", newCommit), undefined);
});

test("stale HTML gets one automatic attempt until the target build actually loads", () => {
  const data = new Map<string, string>();
  const tab = () => ({
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => {
      data.set(key, value);
    },
    removeItem: (key: string) => {
      data.delete(key);
    },
  });
  assert.equal(claimBuildReload(newCommit, tab), true);
  assert.equal(claimBuildReload(newCommit, tab), false);
  confirmBuildLoaded(oldCommit, tab);
  assert.equal(claimBuildReload(newCommit, tab), false);
  confirmBuildLoaded(newCommit, tab);
  assert.equal(claimBuildReload(newCommit, tab), true);
  assert.equal(
    claimBuildReload(newCommit, () => {
      throw new Error("storage unavailable");
    }),
    false,
  );
});

test("drafts in the home composer and inactive sessions prevent data loss on reload", () => {
  const drafts = new ComposerDrafts();
  assert.equal(drafts.hasDraft(), false);
  drafts.set(undefined, " ");
  assert.equal(drafts.hasDraft(), true);
  drafts.moveUnassigned("session-1");
  assert.equal(drafts.get("session-2"), "");
  assert.equal(drafts.hasDraft(), true);
  drafts.set("session-1", "");
  assert.equal(drafts.hasDraft(), false);
});

test("the served frontend, not the brain build, controls the banner and reload guard", async () => {
  const third = "c".repeat(40);
  let info: object = { backend_commit: oldCommit, frontend_commit: newCommit };
  const results: [string, string | undefined][] = [];
  const seen: [string, string | undefined][] = [];
  const old = createBuildVersionCheck(
    oldCommit,
    (warning, target) => results.push([warning, target]),
    async () => Response.json(info),
  );
  const current = createBuildVersionCheck(
    newCommit,
    (warning, target) => seen.push([warning, target]),
    async () => Response.json(info),
  );
  await old.check();
  assert.equal(results.at(-1)?.[1], newCommit);
  await current.check();
  assert.deepEqual(seen.at(-1), ["", undefined], "different backend must not cause a reload");
  info = { backend_commit: oldCommit, frontend_commit: third };
  await current.check();
  assert.equal(seen.at(-1)?.[1], third);
  info = { backend_commit: oldCommit }; // old server fallback
  await current.check();
  assert.equal(seen.at(-1)?.[1], oldCommit);
});

test("dev preview makes no version check request", async () => {
  const check = createBuildVersionCheck(
    "dev",
    () => assert.fail("unexpected version warning"),
    async () => assert.fail("unexpected fetch"),
  );
  await check.check();
});

test("returning to the foreground checks once and cleanup stops checks", () => {
  const page = Object.assign(new EventTarget(), { visibilityState: "hidden" as DocumentVisibilityState });
  let checks = 0;
  const stop = watchBuildVisibility(page, () => {
    checks++;
  });
  page.dispatchEvent(new Event("visibilitychange"));
  assert.equal(checks, 0);
  page.visibilityState = "visible";
  page.dispatchEvent(new Event("visibilitychange"));
  assert.equal(checks, 1);
  stop();
  page.dispatchEvent(new Event("visibilitychange"));
  assert.equal(checks, 1);
});
