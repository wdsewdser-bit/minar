// Offline unit tests for scripts/hot-dev.ps1 and deploy.ps1 / deploy-web-only.ps1 deps/dist caching.
// No production paths, real cargo builds, or live keeper mutations.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import test from "node:test";
import { listen } from "../bridge/test/listen.mjs";
import {
  functionsOf,
  load,
  powerShellOutput,
  quote,
  runPowerShell,
  runScript,
  windowsOnly,
} from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

test("hot-dev.ps1 -DryRun plans working-tree hot deploy without creating directories", windowsOnly, async () => {
  const root = tempDir("hot-dev-dry");
  const home = path.join(root, "home");
  const releases = path.join(root, "releases");
  const target = path.join(root, "target");
  const folders = ["-HarnessHome", home, "-ReleaseRoot", releases, "-TargetDir", target];
  const { status, out } = await runScript("hot-dev.ps1", ["-Port", "18899", ...folders, "-DryRun"]);
  assert.equal(status, 0, out);
  assert.match(out, /DRY RUN HOT-DEV:/);
  assert.match(out, /Stamp=[0-9a-f]{8}-dev-\d{8}T\d{6}/);
  assert.match(out, /cargo build --profile hot -p harness-cli/);
  assert.match(out, /HARNESS_BUILD_COMMIT_OVERRIDE=[0-9a-f]{8}-dev-\d{8}T\d{6}/);
  assert.match(out, /junctions: bridge, runners, scripts, web\/dist/);
  assert.match(out, /RequireClaudeReady=False/);
  assert.equal(existsSync(home), false);
  assert.equal(existsSync(releases), false);
  assert.equal(existsSync(target), false);
});

test("hot-dev.ps1 stages slim release with NTFS junctions and prunes old dev dirs safely", windowsOnly, async () => {
  const root = tempDir("hot-dev-stage");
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

  await powerShellOutput(`
    $Utf8=[Text.UTF8Encoding]::new($false)
    ${functionsOf("hot-dev.ps1", ["Log", "Remove-JunctionSafe", "Link-DirOrCopy", "New-SlimDevStage", "Remove-OldDevReleases"])}
    $null = New-SlimDevStage ${quote(fakeRepo)} ${quote(builtExe)} ${quote(stage1)} ${quote(head)} ${quote(stamp1)} 1
    Start-Sleep -Milliseconds 50
    $null = New-SlimDevStage ${quote(fakeRepo)} ${quote(builtExe)} ${quote(stage2)} ${quote(head)} ${quote(stamp2)} 1
    # Verify manifest and prune keeping only newest 1 (stage2), ensuring fakeRepo files survive!
    Remove-OldDevReleases ${quote(devRoot)} @(${quote(stage2)}) 1
  `);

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
});

test(
  "hot-dev.ps1 lightweight smoke checks /healthz backend_commit + WS RPC initialize in <2s",
  windowsOnly,
  async (t) => {
    const root = tempDir("hot-dev-smoke");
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
    const { port } = new URL(await listen(server));
    t.after(() => server.close());

    const invoke = (expected) =>
      runPowerShell(`
    ${functionsOf("hot-dev.ps1", ["Invoke-DevLightSmoke"])}
    Invoke-DevLightSmoke ${port} ${quote(root)} ${quote(expected)}
  `);

    const ok = await invoke(stamp);
    assert.equal(ok.status, 0, ok.out);
    assert.match(ok.out, /Dev smoke OK:/);

    const mismatch = await invoke("00000000-dev-20261219T000000");
    assert.notEqual(mismatch.status, 0, mismatch.out);
    assert.match(mismatch.out, /backend_commit mismatch/);
  },
);

test(
  "deploy.ps1 caches node_modules by package-lock SHA256 via junction and reuses web/dist by tree hash",
  windowsOnly,
  async () => {
    const root = tempDir("deploy-cache");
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

    await powerShellOutput(`
    $Repo=${quote(fakeRepo)}
    $ReleaseRoot=${quote(releaseRoot)}
    $TargetDir=${quote(targetDir)}
    $RunId='cachetest'
    $Utf8=[Text.UTF8Encoding]::new($false)
    ${load("deploy/lib/common.ps1")}
    ${load("deploy/lib/caches.ps1")}
    ${functionsOf("deploy.ps1", ["AssertReleaseBuild", "BuildRelease"])}
    function Log($Message) { Write-Host $Message }
    function CheckBridge($Directory) {}
    function NewReleaseDescriptor($Hash,$Directory) { [pscustomobject]@{commit=$Hash; release=$Directory} }
    function ReadReleaseBuildCommit($Exe) { [IO.File]::ReadAllText($Exe) }
    function Native($Program,$Arguments) {
      if ($Program -eq 'git') {
        & git @Arguments | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "git failed" }
      } elseif ($Program -eq 'npm.cmd') {
        [IO.File]::AppendAllText(${quote(npmLog)}, ($Arguments -join ' ') + [Environment]::NewLine)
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
          [IO.File]::WriteAllText((Join-Path $dist 'build-info.json'), '{"web_commit":"' + ${quote(c1)} + '"}')
        }
      } elseif ($Program -eq 'cargo') {
        $null = [IO.Directory]::CreateDirectory((Join-Path $TargetDir 'release'))
        $head = (& git -C (Join-Path $TargetDir 'deploy-src') rev-parse HEAD | Select-Object -Last 1).Trim()
        [IO.File]::WriteAllText((Join-Path $TargetDir 'release/harness.exe'), $head)
      } else {
        throw "Unexpected Native: $Program"
      }
    }
    $null = BuildRelease ${quote(c1)}
    $null = BuildRelease ${quote(c2)}
  `);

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
  },
);

test(
  "two checkouts with the same package-lock.json share one installation, and removing a link does not touch it",
  windowsOnly,
  async () => {
    const root = tempDir("webonly-cache");
    const releaseRoot = path.join(root, "releases");
    const web1 = path.join(root, "work1", "web");
    const web2 = path.join(root, "work2", "web");
    for (const w of [web1, web2]) {
      mkdirSync(w, { recursive: true });
      writeFileSync(path.join(w, "package.json"), '{"name":"web"}');
      writeFileSync(path.join(w, "package-lock.json"), '{"lockfileVersion":3,"web":true}');
    }
    await powerShellOutput(`
    $ReleaseRoot=${quote(releaseRoot)}
    $Utf8=[Text.UTF8Encoding]::new($false)
    $script:ciCalls=0
    ${load("deploy/lib/common.ps1")}
    ${load("deploy/lib/caches.ps1")}
    function Log($m){}
    function Native($Program,$Arguments) {
      if ($Program -ne 'npm.cmd' -or $Arguments[2] -ne 'ci') { throw "unexpected: $Program $Arguments" }
      $script:ciCalls++
      $nm = Join-Path $Arguments[1] 'node_modules'
      $null = [IO.Directory]::CreateDirectory($nm)
      [IO.File]::WriteAllText((Join-Path $nm 'vite.txt'), 'cached-vite')
    }
    Install-CachedNodeModules 'web' ${quote(web1)}
    Install-CachedNodeModules 'web' ${quote(web2)}
    if ($script:ciCalls -ne 1) { throw "expected 1 npm ci, got $script:ciCalls" }
    Remove-JunctionSafe ${quote(path.join(web1, "node_modules"))}
  `);
    assert.equal(existsSync(path.join(web1, "node_modules")), false);
    assert.equal(lstatSync(path.join(web2, "node_modules")).isSymbolicLink(), true);
    assert.equal(readFileSync(path.join(web2, "node_modules/vite.txt"), "utf8"), "cached-vite");
  },
);
