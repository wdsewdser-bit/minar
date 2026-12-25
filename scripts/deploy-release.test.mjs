// No production paths, actual service startup, or model calls. Run with Node 24 and PowerShell.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { HANG_MS } from "../bridge/test/child.mjs";
import { serve } from "../bridge/test/listen.mjs";
import { functionsOf, load, quote, repo, runPowerShell, scripts, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const one = "a".repeat(40),
  two = "b".repeat(40);
const stagePath = (root, id, hash) => path.join(root, id, hash.slice(0, 12));
const manifest = (dir) => path.join(dir, "deploy-release.json");

async function waitForFile(file) {
  const until = Date.now() + HANG_MS;
  while (Date.now() < until) {
    if (existsSync(file)) return;
    await delay(20);
  }
  throw new Error("the first stage never reached copy: " + file);
}
/** Stages a release with made-up tools. The "binary" of the build contains only its commit. */
function runBuild(root, id, hash, { actual = hash, pauseCopy = false } = {}) {
  return runPowerShell(`
    $Repo=${quote(repo)}
    $ReleaseRoot=${quote(path.join(root, id))}
    $TargetDir=${quote(path.join(root, "target with spaces"))}
    $RunId='fixture'
    $Utf8=[Text.UTF8Encoding]::new($false)
    $ActualBuild=${quote(actual)}
    $PauseCopy=${pauseCopy ? "$true" : "$false"}
    ${load("deploy/lib/common.ps1")}
    ${load("deploy/lib/caches.ps1")}
    ${functionsOf("deploy.ps1", ["AssertReleaseBuild", "BuildRelease"])}
    function Log($Message) {}
    function CheckBridge($Directory) {}
    function NewReleaseDescriptor($Hash,$Directory) { [pscustomobject]@{commit=$Hash; release=$Directory} }
    function ReadReleaseBuildCommit($Exe) { [IO.File]::ReadAllText($Exe) }
    function git {
      if ($args.Count -ge 4 -and $args[0] -eq '-C' -and $args[2] -eq 'rev-parse' -and $args[3] -eq 'HEAD') {
        $marker = Join-Path $args[1] '.git'
        if (Test-Path -LiteralPath $marker -PathType Leaf) {
          $global:LASTEXITCODE = 0
          return [IO.File]::ReadAllText($marker).Trim()
        }
      }
      $global:LASTEXITCODE = 1
      return $null
    }
    function Native($Program,$Arguments) {
      if ($Program -eq 'git') {
        if ($Arguments.Count -ge 4 -and $Arguments[2] -eq 'worktree' -and $Arguments[3] -eq 'prune') { return }
        if ($Arguments.Count -ge 4 -and $Arguments[2] -eq 'clean') { return }
        if ($Arguments.Count -ge 6 -and $Arguments[2] -eq 'checkout') {
          [IO.File]::WriteAllText((Join-Path $Arguments[1] '.git'), $Arguments[$Arguments.Count - 1])
          return
        }
        $dir=$Arguments[$Arguments.Count - 2]
        $rev=$Arguments[$Arguments.Count - 1]
        $null=[IO.Directory]::CreateDirectory((Join-Path $dir 'crates/cli/src'))
        [IO.File]::WriteAllText((Join-Path $dir '.git'),$rev)
        [IO.File]::WriteAllText((Join-Path $dir 'crates/cli/src/build_identity.rs'),'fixture')
        $null=[IO.Directory]::CreateDirectory((Join-Path $dir 'web/dist'))
        [IO.File]::WriteAllText((Join-Path $dir 'web/dist/index.html'),'fixture')
        foreach ($part in @('web','bridge/claude')) {
          $null=[IO.Directory]::CreateDirectory((Join-Path $dir $part))
          [IO.File]::WriteAllText((Join-Path $dir "$part/package-lock.json"),'{}')
        }
      } elseif ($Program -eq 'cargo') {
        $null=[IO.Directory]::CreateDirectory((Join-Path $TargetDir 'release'))
        [IO.File]::WriteAllText((Join-Path $TargetDir 'release/harness.exe'),$ActualBuild)
      } elseif ($Program -eq 'npm.cmd') {
        $null=[IO.Directory]::CreateDirectory((Join-Path $Arguments[1] 'node_modules'))
      } else { throw "Unexpected native command: $Program" }
    }
    function Copy-Item($LiteralPath,$Destination) {
      if ($PauseCopy) {
        # Cargo already returned; this is exactly the unprotected window.
        [IO.File]::WriteAllText(${quote(path.join(root, "copy-ready"))},'ready')
        $until=[DateTime]::UtcNow.AddMilliseconds(${HANG_MS})
        while (!(Test-Path -LiteralPath ${quote(path.join(root, "copy-go"))})) {
          if ([DateTime]::UtcNow -ge $until) { throw 'copy fixture timed out' }
          Start-Sleep -Milliseconds 20
        }
      }
      Microsoft.PowerShell.Management\\Copy-Item -LiteralPath $LiteralPath -Destination $Destination
    }
    $result=BuildRelease ${quote(hash)}
    Write-Output ('STAGED ' + $result.commit)
  `);
}

test("different release roots sharing a Cargo target cannot race the staged copy", windowsOnly, async (t) => {
  const root = tempDir("build guard");
  const first = runBuild(root, "first", one, { pauseCopy: true });
  const resume = () => writeFileSync(path.join(root, "copy-go"), "go");
  t.after(async () => {
    resume(); // Also when an assertion failed: the build would wait on.
    await first;
  });
  await waitForFile(path.join(root, "copy-ready"));
  const competing = await runBuild(root, "second", two);
  resume();
  const complete = await first;
  assert.notEqual(competing.status, 0, competing.out);
  assert.match(competing.out, /Deployment lock is held.*\.minar-deploy-build\.lock/);
  assert.equal(existsSync(stagePath(root, "second", two)), false, "contending runs must be retryable");
  assert.equal(complete.status, 0, complete.out);
  const retry = await runBuild(root, "second", two);
  assert.equal(retry.status, 0, retry.out);
  for (const [id, hash] of [
    ["first", one],
    ["second", two],
  ]) {
    const dir = stagePath(root, id, hash);
    assert.equal(JSON.parse(readFileSync(manifest(dir), "utf8")).commit, hash);
    assert.equal(readFileSync(path.join(dir, "harness.exe"), "utf8"), hash);
  }
});

test("wrong binaries are rejected before manifest publication and on reuse", windowsOnly, async () => {
  const root = tempDir("build guard");
  const wrong = await runBuild(root, "fresh", one, { actual: two });
  assert.notEqual(wrong.status, 0, wrong.out);
  assert.match(wrong.out, /Staged executable build mismatch/);
  assert.equal(existsSync(manifest(stagePath(root, "fresh", one))), false);
  const existing = await runBuild(root, "reused", one);
  assert.equal(existing.status, 0, existing.out);
  const dir = stagePath(root, "reused", one);
  writeFileSync(path.join(dir, "harness.exe"), two);
  const attempt = await runBuild(root, "reused", one);
  assert.notEqual(attempt.status, 0, attempt.out);
  assert.match(attempt.out, /Staged executable build mismatch/);
});

test("hot deployment smoke does not accept a healthy listener with the wrong build", async (t) => {
  const paths = [];
  const origin = await serve(t, (req, res) => {
    paths.push(req.url);
    res.setHeader("Content-Type", "application/json");
    res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: two }));
  });
  const smoke = [path.join(scripts, "instance-smoke.mjs"), new URL(origin).port, "unused.key", one];
  const result = await promisify(execFile)(process.execPath, smoke, { windowsHide: true }).catch((error) => error);
  assert.equal(result.code, 1);
  assert.match(
    result.stdout + result.stderr,
    /Smoke failed at healthz: Backend build does not match requested release/,
  );
  assert.deepEqual(paths, ["/healthz"]);
});

test(
  "a dev build counts as healthy under its own build id, any other release only under its commit",
  windowsOnly,
  async (t) => {
    const stamp = `${one.slice(0, 7)}-dev-20260101T000000`;
    const origin = await serve(t, (_req, res) =>
      res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: stamp })),
    );
    const waitForHealth = async (meta) => {
      const release = tempDir("build id");
      writeFileSync(manifest(release), JSON.stringify(meta));
      return runPowerShell(`
      ${load("deploy/lib/instance.ps1")}
      ${functionsOf("deploy.ps1", ["RunningKeeper", "WaitReleaseHealth"])}
      $Port = ${new URL(origin).port}; $SmokeTimeoutSeconds = 5
      $started = [pscustomobject]@{process = (Get-Process -Id $PID); stderr = 'unused.err'}
      $null = WaitReleaseHealth $started ([pscustomobject]@{commit = '${one}'; release = ${quote(release)}})
      'HEALTHY'
    `);
    };
    const dev = await waitForHealth({ commit: one, dev_stamp: stamp, dev_build: true });
    assert.match(dev.out, /HEALTHY/);
    const other = await waitForHealth({ commit: one });
    assert.notEqual(other.status, 0);
    assert.match(other.out, /Health build mismatch/);
  },
);
