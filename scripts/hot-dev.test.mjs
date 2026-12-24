// Offline unit tests for scripts/hot-dev.ps1 and deploy.ps1 / deploy-web-only.ps1 deps/dist caching.
// No production paths, real cargo builds, or live keeper mutations.

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import {
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../", import.meta.url));
const hotDev = path.join(repo, "scripts", "hot-dev.ps1");
const deploy = path.join(repo, "scripts", "deploy.ps1");
const deployWebOnly = path.join(repo, "scripts", "deploy-web-only.ps1");
const pwsh = process.env.PWSH || (process.platform === "win32" ? "powershell.exe" : "pwsh");
const q = (s) => "'" + s.replaceAll("'", "''") + "'";

function runPsAsync(code, cwd = repo) {
  return new Promise((resolve, reject) => {
    const child = spawn(
      pwsh,
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
      { cwd, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] },
    );
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.once("error", reject);
    child.once("close", (status) => resolve({ status, out: stdout + stderr, stdout, stderr }));
  });
}

function runPs(code, cwd = repo) {
  const result = spawnSync(
    pwsh,
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { cwd, encoding: "utf8", windowsHide: true, timeout: 30_000 },
  );
  assert.ifError(result.error);
  return { status: result.status, out: result.stdout + result.stderr, stdout: result.stdout, stderr: result.stderr };
}

test("hot-dev.ps1 -DryRun plans working-tree hot deploy without creating directories", {
  skip: process.platform !== "win32",
}, () => {
  const root = mkdtempSync(path.join(tmpdir(), "minar-hot-dev-dry-"));
  try {
    const home = path.join(root, "home");
    const releases = path.join(root, "releases");
    const target = path.join(root, "target");
    const p = spawnSync(
      pwsh,
      [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        hotDev,
        "-Port",
        "18899",
        "-HarnessHome",
        home,
        "-ReleaseRoot",
        releases,
        "-TargetDir",
        target,
        "-DryRun",
      ],
      { cwd: repo, encoding: "utf8", timeout: 30_000, windowsHide: true },
    );
    assert.ifError(p.error);
    const out = p.stdout + p.stderr;
    assert.equal(p.status, 0, out);
    assert.match(out, /DRY RUN HOT-DEV:/);
    assert.match(out, /Stamp=[0-9a-f]{8}-dev-\d{8}T\d{6}/);
    assert.match(out, /cargo build --profile hot -p harness-cli/);
    assert.match(out, /HARNESS_BUILD_COMMIT_OVERRIDE=[0-9a-f]{8}-dev-\d{8}T\d{6}/);
    assert.match(out, /junctions: bridge, runners, scripts, web\/dist/);
    assert.match(out, /RequireClaudeReady=False/);
    assert.equal(existsSync(home), false);
    assert.equal(existsSync(releases), false);
    assert.equal(existsSync(target), false);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("hot-dev.ps1 stages slim release with NTFS junctions and prunes old dev dirs safely", {
  skip: process.platform !== "win32",
}, () => {
  const root = mkdtempSync(path.join(tmpdir(), "minar-hot-dev-stage-"));
  try {
    const fakeRepo = path.join(root, "repo");
    for (const dir of ["bridge/claude", "runners/run-code", "scripts", "web/dist"]) {
      mkdirSync(path.join(fakeRepo, dir), { recursive: true });
    }
    writeFileSync(path.join(fakeRepo, "bridge/claude/main.mjs"), "bridge-sentinel");
    writeFileSync(path.join(fakeRepo, "runners/run-code/runner.mjs"), "runner-sentinel");
    writeFileSync(path.join(fakeRepo, "scripts/codex-persistent.mjs"), "script-sentinel");
    writeFileSync(path.join(fakeRepo, "web/dist/index.html"), "<html>sentinel</html>");
    const builtExe = path.join(root, "hot-harness.exe");
    writeFileSync(builtExe, "fake-exe");

    const devRoot = path.join(root, "releases", "dev");
    const head = "a".repeat(40);
    const stamp1 = "aaaaaaaa-dev-20261219T100001";
    const stamp2 = "aaaaaaaa-dev-20261219T100002";
    const stage1 = path.join(devRoot, stamp1);
    const stage2 = path.join(devRoot, stamp2);

    const r = runPs(`
      $ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
      $Utf8=[Text.UTF8Encoding]::new($false)
      $ast=[Management.Automation.Language.Parser]::ParseFile(${q(hotDev)},[ref]$null,[ref]$null)
      foreach ($name in @('Log','Remove-JunctionSafe','Link-DirOrCopy','New-SlimDevStage','Remove-OldDevReleases')) {
        $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
        Invoke-Expression $fn.Extent.Text
      }
      $null = New-SlimDevStage ${q(fakeRepo)} ${q(builtExe)} ${q(stage1)} ${q(head)} ${q(stamp1)} 1
      Start-Sleep -Milliseconds 50
      $null = New-SlimDevStage ${q(fakeRepo)} ${q(builtExe)} ${q(stage2)} ${q(head)} ${q(stamp2)} 1
      # Verify manifest and prune keeping only newest 1 (stage2), ensuring fakeRepo files survive!
      Remove-OldDevReleases ${q(devRoot)} @(${q(stage2)}) 1
      Write-Output 'STAGE_AND_PRUNE_OK'
    `);
    assert.equal(r.status, 0, r.out);
    assert.match(r.out, /STAGE_AND_PRUNE_OK/);

    // stage1 should be pruned, stage2 retained.
    assert.equal(existsSync(stage1), false);
    assert.equal(existsSync(stage2), true);
    assert.equal(readFileSync(path.join(stage2, "harness.exe"), "utf8"), "fake-exe");

    // Verify junctions point to fakeRepo and are reparse points.
    for (const rel of ["bridge", "runners", "scripts", "web/dist"]) {
      const p = path.join(stage2, rel);
      assert.equal(lstatSync(p).isSymbolicLink(), true, `${rel} should be a junction/reparse point`);
    }
    assert.equal(readFileSync(path.join(stage2, "bridge/claude/main.mjs"), "utf8"), "bridge-sentinel");
    assert.equal(readFileSync(path.join(stage2, "web/dist/index.html"), "utf8"), "<html>sentinel</html>");

    // Verify deploy-release.json compatibility with keeper Peer::spawn & hot::preflight.
    const meta = JSON.parse(readFileSync(path.join(stage2, "deploy-release.json"), "utf8"));
    assert.equal(meta.commit, head);
    assert.equal(meta.dev_stamp, stamp2);
    assert.equal(meta.hot_protocol, 1);
    assert.equal(meta.dev_build, true);

    // Crucial: pruning stage1 must NOT delete any file in fakeRepo!
    assert.equal(readFileSync(path.join(fakeRepo, "bridge/claude/main.mjs"), "utf8"), "bridge-sentinel");
    assert.equal(readFileSync(path.join(fakeRepo, "web/dist/index.html"), "utf8"), "<html>sentinel</html>");
  } finally {
    // Clean up junctions cleanly before rmSync.
    rmSync(root, { recursive: true, force: true });
  }
});

test("hot-dev.ps1 lightweight smoke checks /healthz backend_commit + WS RPC initialize in <2s", {
  skip: process.platform !== "win32",
}, async (t) => {
  const root = mkdtempSync(path.join(tmpdir(), "minar-hot-dev-smoke-"));
  const token = "f".repeat(64);
  const stamp = "12345678-dev-20261219T120000";
  writeFileSync(path.join(root, "auth.key"), token);

  // Minimal HTTP /healthz + RFC6455 WebSocket /rpc server responding to `initialize`.
  const server = createServer((req, res) => {
    if (req.url === "/healthz") {
      res.setHeader("Content-Type", "application/json");
      res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: stamp }));
      return;
    }
    res.statusCode = 404;
    res.end();
  });
  server.on("upgrade", (req, socket) => {
    assert.equal(req.url, "/rpc");
    assert.equal(req.headers.authorization, `Bearer ${token}`);
    const key = req.headers["sec-websocket-key"];
    const accept = createHash("sha1")
      .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
      .digest("base64");
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\n" +
        "Upgrade: websocket\r\n" +
        "Connection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${accept}\r\n` +
        "Sec-WebSocket-Protocol: harness.rpc.v1\r\n\r\n",
    );
    let replied = false;
    socket.on("data", (chunk) => {
      if (!replied) {
        replied = true;
        const payload = Buffer.from(
          JSON.stringify({
            jsonrpc: "2.0",
            id: "1",
            result: { protocol: { major: 1, minor: 0 } },
          }),
        );
        const frame = Buffer.concat([Buffer.from([0x81, payload.length]), payload]);
        socket.write(frame);
        return;
      }
      if ((chunk[0] & 0x0f) === 0x08) {
        socket.end(Buffer.from([0x88, 0x00]));
      }
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => {
    server.close();
    rmSync(root, { recursive: true, force: true });
  });
  const port = server.address().port;

  const invoke = (expected) =>
    runPsAsync(`
    $ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
    $ast=[Management.Automation.Language.Parser]::ParseFile(${q(hotDev)},[ref]$null,[ref]$null)
    $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Invoke-DevLightSmoke'},$true)
    Invoke-Expression $fn.Extent.Text
    Invoke-DevLightSmoke ${port} ${q(root)} ${q(expected)}
  `);

  const ok = await invoke(stamp);
  assert.equal(ok.status, 0, ok.out);
  assert.match(ok.out, /Dev smoke OK:/);

  const mismatch = await invoke("00000000-dev-20261219T000000");
  assert.notEqual(mismatch.status, 0, mismatch.out);
  assert.match(mismatch.out, /backend_commit mismatch/);
});

test("deploy.ps1 caches node_modules by package-lock SHA256 via junction and reuses web/dist by tree hash", {
  skip: process.platform !== "win32",
}, () => {
  const root = mkdtempSync(path.join(tmpdir(), "minar-deploy-cache-"));
  try {
    const fakeRepo = path.join(root, "repo");
    mkdirSync(path.join(fakeRepo, "web"), { recursive: true });
    mkdirSync(path.join(fakeRepo, "bridge/claude"), { recursive: true });
    writeFileSync(path.join(fakeRepo, "web/package.json"), '{"name":"web"}');
    writeFileSync(path.join(fakeRepo, "web/package-lock.json"), '{"lockfileVersion":3,"name":"web"}');
    writeFileSync(path.join(fakeRepo, "bridge/claude/package.json"), '{"name":"bridge"}');
    writeFileSync(path.join(fakeRepo, "bridge/claude/package-lock.json"), '{"lockfileVersion":3,"name":"bridge"}');
    writeFileSync(path.join(fakeRepo, "crates_marker.txt"), "v1");
    const git = (args) => {
      const r = spawnSync("git", ["-C", fakeRepo, ...args], { encoding: "utf8", windowsHide: true });
      assert.equal(r.status, 0, r.stdout + r.stderr);
      return r.stdout.trim();
    };
    git(["init"]);
    git(["config", "user.email", "test@example.com"]);
    git(["config", "user.name", "Test"]);
    git(["add", "."]);
    git(["commit", "-m", "c1"]);
    const c1 = git(["rev-parse", "HEAD"]);
    // Second commit touches only non-web file -> web/ git tree hash is identical!
    writeFileSync(path.join(fakeRepo, "crates_marker.txt"), "v2");
    git(["add", "."]);
    git(["commit", "-m", "c2"]);
    const c2 = git(["rev-parse", "HEAD"]);

    const releaseRoot = path.join(root, "releases");
    const targetDir = path.join(root, "target");
    const npmLog = path.join(root, "npm-calls.log");

    const r = runPs(`
      $ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
      $Repo=${q(fakeRepo)}
      $ReleaseRoot=${q(releaseRoot)}
      $TargetDir=${q(targetDir)}
      $RunId='cachetest'
      $Utf8=[Text.UTF8Encoding]::new($false)
      $ast=[Management.Automation.Language.Parser]::ParseFile(${q(deploy)},[ref]$null,[ref]$null)
      foreach ($name in @('LockFile','JsonWrite','AssertReleaseBuild','BuildRelease')) {
        $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
        Invoke-Expression $fn.Extent.Text
      }
      function Log($Message) { Write-Host $Message }
      function CheckBridge($Directory) {}
      function NewReleaseDescriptor($Hash,$Directory) { [pscustomobject]@{commit=$Hash; release=$Directory} }
      function ReadReleaseBuildCommit($Exe) { [IO.File]::ReadAllText($Exe) }
      function Native($Program,$Arguments) {
        if ($Program -eq 'git') {
          & git @Arguments | Out-Host
          if ($LASTEXITCODE -ne 0) { throw "git failed" }
        } elseif ($Program -eq 'npm.cmd') {
          [IO.File]::AppendAllText(${q(npmLog)}, ($Arguments -join ' ') + [Environment]::NewLine)
          $prefix = $Arguments[1]
          $resolvedPrefix = if ([IO.Path]::IsPathRooted($prefix)) { $prefix } else { Join-Path $PWD.ProviderPath $prefix }
          if ($Arguments[2] -eq 'ci') {
            $nm = Join-Path $resolvedPrefix 'node_modules'
            $null = [IO.Directory]::CreateDirectory($nm)
            [IO.File]::WriteAllText((Join-Path $nm 'pkg.txt'), 'installed')
          } elseif ($Arguments[2] -eq 'run' -and $Arguments[3] -eq 'build') {
            $dist = Join-Path $resolvedPrefix 'dist'
            $null = [IO.Directory]::CreateDirectory($dist)
            [IO.File]::WriteAllText((Join-Path $dist 'index.html'), '<html>built</html>')
            [IO.File]::WriteAllText((Join-Path $dist 'build-info.json'), '{"web_commit":"' + ${q(c1)} + '"}')
          }
        } elseif ($Program -eq 'cargo') {
          $null = [IO.Directory]::CreateDirectory((Join-Path $TargetDir 'release'))
          $head = (& git -C (Join-Path $TargetDir 'deploy-src') rev-parse HEAD | Select-Object -Last 1).Trim()
          [IO.File]::WriteAllText((Join-Path $TargetDir 'release/harness.exe'), $head)
        } else {
          throw "Unexpected Native: $Program"
        }
      }
      $null = BuildRelease ${q(c1)}
      $null = BuildRelease ${q(c2)}
      Write-Output 'CACHE_TEST_OK'
    `);
    assert.equal(r.status, 0, r.out);
    assert.match(r.out, /CACHE_TEST_OK/);

    const calls = readFileSync(npmLog, "utf8").trim().split(/\r?\n/);
    // c1 populates bridge-claude (1 ci), web (1 ci), and web build (1 run build) = 3 npm calls.
    // c2 MUST hit cache for bridge-claude AND web/dist = 0 additional npm calls!
    assert.equal(
      calls.length,
      3,
      `Expected exactly 3 npm calls across 2 commits, got ${calls.length}: ${calls.join(" | ")}`,
    );

    // Verify junctions in both releases point into .deps-cache.
    for (const hash of [c1, c2]) {
      const rel = path.join(releaseRoot, hash.slice(0, 12));
      assert.equal(lstatSync(path.join(rel, "bridge/claude/node_modules")).isSymbolicLink(), true);
      assert.equal(readFileSync(path.join(rel, "bridge/claude/node_modules/pkg.txt"), "utf8"), "installed");
      assert.equal(readFileSync(path.join(rel, "web/dist/index.html"), "utf8"), "<html>built</html>");
    }
    const cacheEntries = readdirSync(path.join(releaseRoot, ".deps-cache"));
    assert.ok(cacheEntries.some((e) => e.startsWith("bridge-claude-")));
    assert.ok(cacheEntries.some((e) => e.startsWith("web-")));
    assert.ok(cacheEntries.some((e) => e.startsWith("web-dist-")));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("deploy-web-only.ps1 caches web/node_modules via junction and safely unlinks junction without touching cache", {
  skip: process.platform !== "win32",
}, () => {
  const root = mkdtempSync(path.join(tmpdir(), "minar-webonly-cache-"));
  try {
    const releaseRoot = path.join(root, "releases");
    const web1 = path.join(root, "work1", "web");
    const web2 = path.join(root, "work2", "web");
    for (const w of [web1, web2]) {
      mkdirSync(w, { recursive: true });
      writeFileSync(path.join(w, "package.json"), '{"name":"web"}');
      writeFileSync(path.join(w, "package-lock.json"), '{"lockfileVersion":3,"web":true}');
    }
    const r = runPs(`
      $ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
      $HarnessHome=${q(path.join(root, "home"))}
      $ReleaseRoot=${q(releaseRoot)}
      $RunId='webonlytest'
      $Utf8=[Text.UTF8Encoding]::new($false)
      $script:ciCalls=0
      function Log($m){}
      function Native($Program,$Arguments) {
        if ($Program -ne 'npm.cmd' -or $Arguments[2] -ne 'ci') { throw "unexpected: $Program $Arguments" }
        $script:ciCalls++
        $nm = Join-Path $Arguments[1] 'node_modules'
        $null = [IO.Directory]::CreateDirectory($nm)
        [IO.File]::WriteAllText((Join-Path $nm 'vite.txt'), 'cached-vite')
      }
      . ${q(deployWebOnly)}
      $link1 = Install-WebOnlyCachedModules ${q(web1)}
      $link2 = Install-WebOnlyCachedModules ${q(web2)}
      if ($script:ciCalls -ne 1) { throw "expected 1 npm ci, got $script:ciCalls" }
      Remove-JunctionSafe $link1
      Write-Output "CI_CALLS=$script:ciCalls"
    `);
    assert.equal(r.status, 0, r.out);
    assert.match(r.out, /CI_CALLS=1/);
    assert.equal(existsSync(path.join(web1, "node_modules")), false);
    assert.equal(lstatSync(path.join(web2, "node_modules")).isSymbolicLink(), true);
    assert.equal(readFileSync(path.join(web2, "node_modules/vite.txt"), "utf8"), "cached-vite");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
