// The real disk-check.ps1 on temporary directories, with a port that nothing listens on.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { load, quote, runPowerShell, scripts } from "./powershell.mjs";

const skip = process.platform !== "win32";

async function fixture(t) {
  const root = mkdtempSync(path.join(tmpdir(), "minar-disk-check-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address();
  await new Promise((done) => server.close(done));
  const releases = path.join(root, "releases");
  const put = (file, content = "x") => {
    mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    writeFileSync(path.join(root, file), content);
    return path.join(root, file);
  };
  put("home/keep.txt");
  return {
    root,
    releases,
    put,
    /** Creates release directories, oldest first; the script orders them by creation time. */
    async addReleases(...names) {
      for (const name of names) {
        put(`releases/${name}/harness.txt`);
        await new Promise((done) => setTimeout(done, 20));
      }
    },
    left: () => readdirSync(releases).filter((name) => /^[a-f0-9]{12}$/.test(name)),
    /** Returns the output including warnings, which PowerShell writes to stderr here. */
    async run(flags = "", before = "") {
      const result = await runPowerShell(`${before}
& ${quote(path.join(scripts, "disk-check.ps1"))} -HarnessHome ${quote(path.join(root, "home"))} -ReleasesDir ${quote(releases)} \`
  -TargetDir ${quote(path.join(root, "target"))} -TmpDir ${quote(path.join(root, "tmp"))} -RunsDir ${quote(path.join(root, "runs"))} -Port ${port} ${flags}`);
      assert.equal(result.status, 0, result.out);
      return result.out;
    },
  };
}

test("a check prints the free space only; -Report adds the directory sizes", { skip }, async (t) => {
  const disk = await fixture(t);
  disk.put("runs/one/file.txt", "x".repeat(2048));
  const check = await disk.run();
  assert.match(check, /=== Disk Check: .* Free [\d.,]+ GB/);
  assert.doesNotMatch(check, /Total: /);
  assert.match(await disk.run("-Report"), /\[.*runs\] Total: 2\.00 KB \(1 subdirs\)/);
});

test("the directories come from the environment, with the build cache in the release root", { skip }, async (t) => {
  const { root } = await fixture(t);
  const roots = async (environment) => {
    const names = ["HARNESS_HOME", "HARNESS_RELEASE_ROOT", "CARGO_TARGET_DIR", "HARNESS_TMP_ROOT", "HARNESS_RUNS_ROOT"];
    const set = names.map(
      (name) => `$env:${name} = ${environment[name] ? quote(path.join(root, environment[name])) : "$null"}`,
    );
    const { status, out } = await runPowerShell(
      `${set.join("\n")}\n& ${quote(path.join(scripts, "disk-check.ps1"))} -Report`,
    );
    assert.equal(status, 0, out);
    return [...out.matchAll(/^\[(.*?)\]/gm)].map((line) => path.relative(root, line[1]).replaceAll("\\", "/"));
  };
  assert.deepEqual(await roots({ HARNESS_HOME: "h" }), ["h/releases/.cargo-target", "h/releases", "h/tmp", "h/runs"]);
  assert.deepEqual(await roots({ HARNESS_HOME: "h", HARNESS_RELEASE_ROOT: "r" }), [
    "r/.cargo-target",
    "r",
    "h/tmp",
    "h/runs",
  ]);
  assert.deepEqual(
    await roots({ HARNESS_HOME: "h", CARGO_TARGET_DIR: "c", HARNESS_TMP_ROOT: "t", HARNESS_RUNS_ROOT: "u" }),
    ["c", "h/releases", "t", "u"],
  );
});

test("-Clean keeps the releases of every home that uses the release root", { skip }, async (t) => {
  const disk = await fixture(t);
  const releases = "0123456789".split("").map((digit) => digit.repeat(12));
  const [unused, current, rollback, keeper, keeperRollback, running, held, newest] = releases;
  await disk.addReleases(...releases.slice(0, 8));
  const release = (name) => path.join(disk.releases, name);
  disk.put("home/deploy-state-8787.json", JSON.stringify({ previous: { release: release(rollback) } }));
  disk.put(
    "other-home/deploy-state-9000.json",
    JSON.stringify({
      current: { exe: path.join(release(current), "harness.exe") },
      keeper: {
        id: 0x7ffffffc,
        exe: path.join(release(keeper), "harness.exe"),
        previous_brain_release: release(keeperRollback),
      },
    }),
  );
  copyFileSync(process.env.ComSpec, path.join(release(running), "harness.exe"));
  const child = spawn(path.join(release(running), "harness.exe"), ["/d", "/k"], { windowsHide: true });
  let out;
  try {
    await once(child.stdout, "data");
    out = await disk.run(
      "-Clean -KeepLatest 1",
      `${load("deploy/lib/instance.ps1")}
foreach ($name in 'deleted-home', 'other-home', 'other-home') { Register-HarnessHome ${quote(disk.releases)} (Join-Path ${quote(disk.root)} $name) }
$held = [IO.File]::Open(${quote(path.join(release(held), "harness.txt"))}, 'Open', 'Read', 'None')`,
    );
  } finally {
    // The directory of a running program cannot be deleted.
    child.kill();
    await once(child, "exit");
  }
  assert.match(out, new RegExp(`Skip \\(cannot remove\\): .*${held}`), "one failed removal does not stop the others");
  assert.deepEqual(disk.left(), [current, rollback, keeper, keeperRollback, running, held, newest], out);
  assert.equal(existsSync(release(unused)), false);
  assert.equal(
    readFileSync(path.join(disk.releases, ".homes"), "utf8"),
    ["deleted-home", "other-home"].map((name) => `${path.join(disk.root, name)}\r\n`).join(""),
  );
});

test("-Clean deletes cached dependencies that nothing links to", { skip }, async (t) => {
  const disk = await fixture(t);
  const id = (digit) => digit.repeat(16);
  for (const name of ["bridge-claude-1", "bridge-claude-2", "bridge-claude-3", "web-1", "web-dist-1", "web-dist-2"]) {
    const entry = name.replace(/\d$/, (digit) => id(digit));
    disk.put(`releases/.deps-cache/${entry}/${/dist/.test(name) ? "dist/index.html" : "node_modules/pkg/index.js"}`);
    disk.put(`releases/.deps-cache/.lock-${entry}`, "");
    await new Promise((done) => setTimeout(done, 20));
  }
  disk.put(`releases/.deps-cache/.tmp-web-${id("9")}-run/node_modules/pkg/index.js`);
  const [old, kept] = ["a".repeat(12), "b".repeat(12)];
  await disk.addReleases(old, kept);
  const link = (release, entry) => {
    const at = path.join(disk.releases, release, "bridge", "claude", "node_modules");
    mkdirSync(path.dirname(at), { recursive: true });
    symlinkSync(path.join(disk.releases, ".deps-cache", entry, "node_modules"), at, "junction");
  };
  link(old, `bridge-claude-${id("2")}`);
  link(kept, `bridge-claude-${id("1")}`);
  const plan = await disk.run("-Clean -WhatIf -KeepLatest 1");
  assert.match(plan, new RegExp(`bridge-claude-${id("2")}`), "its only release goes away as well");
  assert.equal(existsSync(path.join(disk.releases, old)), true);

  const out = await disk.run("-Clean -KeepLatest 1");
  assert.deepEqual(disk.left(), [kept], out);
  assert.deepEqual(
    readdirSync(path.join(disk.releases, ".deps-cache")).sort(),
    ["bridge-claude-1", "bridge-claude-3", "web-1", "web-dist-2"]
      .map((name) => name.replace(/\d$/, (digit) => id(digit)))
      .flatMap((entry) => [`.lock-${entry}`, entry])
      .sort(),
    out,
  );
  assert.equal(
    existsSync(path.join(disk.releases, kept, "bridge", "claude", "node_modules", "pkg", "index.js")),
    true,
    "a linked entry keeps its files",
  );
});

test("deleting a release leaves the shared files behind its links alone", { skip }, async (t) => {
  const disk = await fixture(t);
  const [old, kept] = ["a".repeat(12), "b".repeat(12)];
  await disk.addReleases(old, kept);
  const entry = `bridge-claude-${"1".repeat(16)}`;
  const shared = disk.put(`releases/.deps-cache/${entry}/node_modules/pkg/index.js`);
  for (const release of [old, kept]) {
    const at = path.join(disk.releases, release, "bridge", "claude", "node_modules");
    mkdirSync(path.dirname(at), { recursive: true });
    symlinkSync(path.join(disk.releases, ".deps-cache", entry, "node_modules"), at, "junction");
  }
  await disk.run("-Clean -ReleasesOnly -KeepLatest 1");
  assert.deepEqual(disk.left(), [kept]);
  assert.equal(existsSync(shared), true);
});
