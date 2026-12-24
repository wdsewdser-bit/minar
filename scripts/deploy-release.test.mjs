// No production paths, actual service startup, or model calls. Run with Node 24 and PowerShell.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { functionsOf, load, runPowerShell } from "./test/powershell.mjs";

const deploy = fileURLToPath(new URL("./deploy.ps1", import.meta.url));
const smoke = fileURLToPath(new URL("./instance-smoke.mjs", import.meta.url));
const pwsh = process.env.PWSH || (process.platform === "win32" ? "powershell.exe" : "pwsh");
const quote = (text) => "'" + text.replaceAll("'", "''") + "'";
const one = "a".repeat(40),
  two = "b".repeat(40);
const stagePath = (root, id, hash) => path.join(root, id, hash.slice(0, 12));
const manifest = (dir) => path.join(dir, "deploy-release.json");

function spawnFixture(t, exe, args) {
  const child = spawn(exe, args, { windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
  let log = "";
  for (const fd of [child.stdout, child.stderr]) {
    fd.setEncoding("utf8");
    fd.on("data", (chunk) => {
      log += chunk;
    });
  }
  const done = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", (code) => resolve({ code, log }));
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await done;
  });
  return done;
}
async function waitForFile(file) {
  const until = Date.now() + 10_000;
  while (Date.now() < until) {
    if (existsSync(file)) return;
    await delay(20);
  }
  throw new Error("the first stage never reached copy: " + file);
}
function runBuild(t, root, id, hash, { actual = hash, pauseCopy = false } = {}) {
  const script = `
    $ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
    $Repo=${quote(path.dirname(path.dirname(deploy)))}
    $ReleaseRoot=${quote(path.join(root, id))}
    $TargetDir=${quote(path.join(root, "target with spaces"))}
    $RunId='fixture'
    $Utf8=[Text.UTF8Encoding]::new($false)
    $ActualBuild=${quote(actual)}
    $PauseCopy=${pauseCopy ? "$true" : "$false"}
    $ast=[Management.Automation.Language.Parser]::ParseFile(${quote(deploy)},[ref]$null,[ref]$null)
    foreach ($name in @('LockFile','JsonWrite','AssertReleaseBuild','BuildRelease')) {
      $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
      if ($fn) { Invoke-Expression $fn.Extent.Text }
    }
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
      } elseif ($Program -eq 'cargo') {
        $null=[IO.Directory]::CreateDirectory((Join-Path $TargetDir 'release'))
        [IO.File]::WriteAllText((Join-Path $TargetDir 'release/harness.exe'),$ActualBuild)
      } elseif ($Program -ne 'npm.cmd') { throw "Unexpected native command: $Program" }
    }
    function Copy-Item($LiteralPath,$Destination) {
      if ($PauseCopy) {
        # Cargo already returned; this is exactly the unprotected window.
        [IO.File]::WriteAllText(${quote(path.join(root, "copy-ready"))},'ready')
        $until=[DateTime]::UtcNow.AddSeconds(20)
        while (!(Test-Path -LiteralPath ${quote(path.join(root, "copy-go"))})) {
          if ([DateTime]::UtcNow -ge $until) { throw 'copy fixture timed out' }
          Start-Sleep -Milliseconds 20
        }
      }
      Microsoft.PowerShell.Management\\Copy-Item -LiteralPath $LiteralPath -Destination $Destination
    }
    $result=BuildRelease ${quote(hash)}
    Write-Output ('STAGED ' + $result.commit)
  `;
  return spawnFixture(t, pwsh, [
    "-NoProfile",
    "-NonInteractive",
    "-EncodedCommand",
    Buffer.from(script, "utf16le").toString("base64"),
  ]);
}
async function isolated(testBody) {
  const root = mkdtempSync(path.join(tmpdir(), "minar-build-guard-"));
  // Run fixture cleanup and reap children before deleting their workspace.
  const cleanup = [];
  const fixture = { after: (fn) => cleanup.push(fn) };
  try {
    await testBody(fixture, root);
  } finally {
    try {
      for (const fn of cleanup) await fn();
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  }
}

test("different release roots sharing a Cargo target cannot race the staged copy", { timeout: 30_000 }, () =>
  isolated(async (fixture, root) => {
    const first = runBuild(fixture, root, "first", one, { pauseCopy: true });
    await waitForFile(path.join(root, "copy-ready"));
    const competing = await runBuild(fixture, root, "second", two);
    writeFileSync(path.join(root, "copy-go"), "go");
    const complete = await first;
    assert.notEqual(competing.code, 0, competing.log);
    assert.match(competing.log, /Deployment lock is held.*\.minar-deploy-build\.lock/);
    assert.equal(existsSync(stagePath(root, "second", two)), false, "contending runs must be retryable");
    assert.equal(complete.code, 0, complete.log);
    const retry = await runBuild(fixture, root, "second", two);
    assert.equal(retry.code, 0, retry.log);
    for (const [id, hash] of [
      ["first", one],
      ["second", two],
    ]) {
      const dir = stagePath(root, id, hash);
      assert.equal(JSON.parse(readFileSync(manifest(dir), "utf8")).commit, hash);
      assert.equal(readFileSync(path.join(dir, "harness.exe"), "utf8"), hash);
    }
  }),
);

test("wrong binaries are rejected before manifest publication and on reuse", { timeout: 30_000 }, () =>
  isolated(async (fixture, root) => {
    const wrong = await runBuild(fixture, root, "fresh", one, { actual: two });
    assert.notEqual(wrong.code, 0, wrong.log);
    assert.match(wrong.log, /Staged executable build mismatch/);
    assert.equal(existsSync(manifest(stagePath(root, "fresh", one))), false);
    const existing = await runBuild(fixture, root, "reused", one);
    assert.equal(existing.code, 0, existing.log);
    const dir = stagePath(root, "reused", one);
    writeFileSync(path.join(dir, "harness.exe"), two);
    const attempt = await runBuild(fixture, root, "reused", one);
    assert.notEqual(attempt.code, 0, attempt.log);
    assert.match(attempt.log, /Staged executable build mismatch/);
  }),
);

test("hot deployment smoke does not accept a healthy listener with the wrong build", async (t) => {
  const paths = [];
  const server = createServer((req, res) => {
    paths.push(req.url);
    res.setHeader("Content-Type", "application/json");
    res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: two }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const result = await spawnFixture(t, process.execPath, [smoke, String(server.address().port), "unused.key", one]);
  assert.equal(result.code, 1);
  assert.match(result.log, /Smoke failed at healthz: Backend build does not match requested release/);
  assert.deepEqual(paths, ["/healthz"]);
});

test("a dev build counts as healthy under its own build id, any other release only under its commit", async (t) => {
  const stamp = `${one.slice(0, 7)}-dev-20260101T000000`;
  const server = createServer((_req, res) =>
    res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: stamp })),
  );
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const waitForHealth = async (meta) => {
    const release = mkdtempSync(path.join(tmpdir(), "minar-build-id-"));
    t.after(() => rmSync(release, { recursive: true, force: true }));
    writeFileSync(manifest(release), JSON.stringify(meta));
    return runPowerShell(`
      ${load("instance-tools.ps1")}
      ${functionsOf("deploy.ps1", ["RunningKeeper", "WaitReleaseHealth"])}
      $Port = ${server.address().port}; $SmokeTimeoutSeconds = 5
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
});
