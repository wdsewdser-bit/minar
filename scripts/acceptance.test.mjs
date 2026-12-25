import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import test from "node:test";
import { functionsOf, powerShellOutput, quote, runScript, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const profile = () => tempDir("acceptance");
const run = (home, ...args) => runScript("acceptance.ps1", args, { env: { ...process.env, USERPROFILE: home } });

test("the port of the installed service is rejected before directories or resets", windowsOnly, async () => {
  const home = profile();
  const result = await run(home, "Start", "-Port", "8787", "-Reset");
  assert.equal(result.status, 1, result.out);
  assert.match(result.out, /invalid or reserved/);
  assert.equal(existsSync(join(home, ".harness-accept")), false);
});

test("refuses an occupied port and preserves its process and existing acceptance data", windowsOnly, async (t) => {
  const server = createServer((socket) => socket.end("still running"));
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  const home = profile(),
    root = join(home, ".harness-accept");
  mkdirSync(join(root, "instance"), { recursive: true });
  writeFileSync(join(root, "acceptance-layout-v1"), "Harness acceptance layout v1");
  const fixture = join(root, "instance", "keep-me");
  writeFileSync(fixture, "retained");
  const { port } = server.address();
  const result = await run(home, "Start", "-Port", String(port), "-Reset");
  assert.equal(result.status, 1, result.out);
  assert.match(result.out, /is occupied; nothing was stopped/);
  assert.equal(server.listening, true);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});

test("cannot reset an unmarked directory", windowsOnly, async () => {
  const home = profile(),
    root = join(home, ".harness-accept");
  mkdirSync(root);
  const fixture = join(root, "user-data");
  writeFileSync(fixture, "retained");
  const result = await run(home, "Start", "-Reset");
  assert.equal(result.status, 1, result.out);
  assert.match(result.out, /Refusing to use unmarked directory/);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});

test("a start deletes the folders of earlier runs, but nothing else", windowsOnly, async () => {
  const runs = join(profile(), "runs");
  for (const name of ["a".repeat(32), "0123456789abcdef".repeat(2), "my notes"]) {
    mkdirSync(join(runs, name), { recursive: true });
    writeFileSync(join(runs, name, "harness.exe"), "program");
  }
  await powerShellOutput(`
    ${functionsOf("acceptance.ps1", ["RemoveOldRuns"])}
    $Runs = ${quote(runs)}
    RemoveOldRuns
  `);
  assert.deepEqual(readdirSync(runs), ["my notes"]);
});

test("a start with -Commit keeps only the checkout of that commit and those with changes", windowsOnly, async () => {
  const folder = profile();
  const repo = join(folder, "repo"),
    sources = join(folder, "sources");
  const git = (...args) => execFileSync("git", ["-C", repo, ...args], { encoding: "utf8", stdio: "pipe" }).trim();
  mkdirSync(repo);
  git("init", "--quiet");
  const commit = (text) => {
    writeFileSync(join(repo, "file"), text);
    git("add", "file");
    git("-c", "user.name=test", "-c", "user.email=test@example.invalid", "commit", "--quiet", "-m", text);
    return git("rev-parse", "HEAD");
  };
  const [old, edited, wanted] = ["one", "two", "three"].map(commit);
  for (const hash of [old, edited]) git("worktree", "add", "--quiet", "--detach", join(sources, hash), hash);
  writeFileSync(join(sources, edited, "file"), "my change");
  await powerShellOutput(`
    ${functionsOf("acceptance.ps1", ["RejectLink", "GitValue", "RemoveOldSources", "PrepareSource"])}
    $Repo = ${quote(repo)}; $Sources = ${quote(sources)}; $TargetDir = 'target'; $Profile = 'debug'
    function Native($Program, $Arguments) { if ($Program -eq 'git') { & git @Arguments } }
    PrepareSource '${wanted}'
  `);
  assert.deepEqual(readdirSync(sources).sort(), [edited, wanted].sort());
});
