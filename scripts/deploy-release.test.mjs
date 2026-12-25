// BuildRelease of deploy.ps1 on a real git repository, where only npm and cargo are fakes; and which answer counts as
// the healthy start of a release.
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { once } from "node:events";
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import { describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { functionsOf, load, quote, runPowerShell, scripts } from "./test/powershell.mjs";
import { tempFolder } from "./test/resources.mjs";

const skip = process.platform !== "win32";
const read = (...parts) => readFileSync(path.join(...parts), "utf8");

/** Two commits that differ only outside of web/, and the build of either into a release root. */
function builder() {
  const root = tempFolder("minar build test-");
  const repository = path.join(root, "repo");
  const git = (...args) =>
    execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.com", ...args], {
      cwd: repository,
      encoding: "utf8",
      windowsHide: true,
    }).trim();
  const write = (file, content) => {
    mkdirSync(path.dirname(path.join(repository, file)), { recursive: true });
    writeFileSync(path.join(repository, file), content);
  };
  for (const folder of ["web", "bridge/claude"]) {
    write(`${folder}/package.json`, "{}");
    write(`${folder}/package-lock.json`, JSON.stringify({ name: folder }));
  }
  git("init", "--quiet");
  const commits = ["1", "2"].map((content) => {
    // The program of a release with this file must report the commit it was built from.
    write("crates/cli/src/build_identity.rs", content);
    git("add", ".");
    git("commit", "--quiet", "-m", content);
    return git("rev-parse", "HEAD");
  });
  const at = (name) => path.join(root, name);
  return {
    commits,
    at,
    release: (releases, commit) => path.join(root, releases, commit.slice(0, 12)),
    /** What npm and cargo were asked to do. */
    calls: () => read(root, "calls").trim().split("\n"),
    /** `built` is the commit that the program reports, `pause` waits before the program is copied. */
    build: (releases, commit, { built, pause = false } = {}) =>
      runPowerShell(`${functionsOf("deploy.ps1", ["LockFile", "JsonWrite", "AssertReleaseBuild", "BuildRelease"])}
        $Repo = ${quote(repository)}; $ReleaseRoot = ${quote(at(releases))}; $TargetDir = ${quote(at("target with spaces"))}
        $RunId = 'fixture'; $Utf8 = [Text.UTF8Encoding]::new($false)
        function Log($Message) {}
        function CheckBridge($Directory) {}
        function NewReleaseDescriptor($Hash, $Directory) { [pscustomobject]@{commit = $Hash; release = $Directory} }
        function ReadReleaseBuildCommit($Exe) { [IO.File]::ReadAllText($Exe) }
        function Native($Program, $Arguments) {
          if ($Program -eq 'git') {
            & git @Arguments | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "git failed: $Arguments" }
            return
          }
          $what = if ($Program -eq 'cargo') { 'cargo' } else { "npm $($Arguments[2])" }
          [IO.File]::AppendAllText(${quote(at("calls"))}, "$what\`n")
          $folder = $Arguments[1]
          if ($what -eq 'cargo') {
            $commit = ${built ? quote(built) : "(& git -C (Join-Path $TargetDir 'deploy-src') rev-parse HEAD).Trim()"}
            $null = New-Item -Force (Join-Path $TargetDir 'release/harness.exe') -Value $commit
          } elseif ($what -eq 'npm ci') {
            $null = New-Item -Force "$folder/node_modules/installed" -Value 'yes'
          } elseif (Test-Path "$folder/node_modules/installed") {
            $null = New-Item -Force "$folder/dist/index.html" -Value 'page'
          } else { throw "$what without dependencies" }
        }
        function Copy-Item($LiteralPath, $Destination) {
          if (${pause ? "$true" : "$false"}) {
            # Cargo is done and has let go of the target folder: only the lock of the script protects the program.
            $null = New-Item ${quote(at("copy-ready"))}
            $limit = [DateTime]::UtcNow.AddSeconds(60)
            while (!(Test-Path ${quote(at("copy-go"))})) {
              if ([DateTime]::UtcNow -ge $limit) { throw 'nobody let the copy go on' }
              Start-Sleep -Milliseconds 20
            }
          }
          Microsoft.PowerShell.Management\\Copy-Item -LiteralPath $LiteralPath -Destination $Destination
        }
        try { $null = BuildRelease ${quote(commit)} } catch { Write-Host $_.Exception.Message; exit 1 }`),
  };
}

describe("BuildRelease", { concurrency: true, skip }, () => {
  test("two release roots that share a cargo target never get the program of the other", async () => {
    const { commits, at, release, build } = builder();
    const [one, two] = commits;
    const first = build("first", one, { pause: true });
    for (const limit = Date.now() + 60_000; !existsSync(at("copy-ready")); await delay(20))
      assert.ok(Date.now() < limit, "the first build never came to the copy");
    const refused = await build("second", two);
    writeFileSync(at("copy-go"), "");
    assert.equal(refused.status, 1, refused.out);
    assert.match(refused.out, /Deployment lock is held.*\.minar-deploy-build\.lock/);
    assert.equal(existsSync(release("second", two)), false, "the refused build can be tried again");
    for (const result of [await first, await build("second", two)]) assert.equal(result.status, 0, result.out);
    for (const folder of [release("first", one), release("second", two)]) {
      const { commit } = JSON.parse(read(folder, "deploy-release.json"));
      assert.equal(commit.slice(0, 12), path.basename(folder));
      assert.equal(read(folder, "harness.exe"), commit);
    }
  });

  test("the program of another commit is refused, in a new release and in one that is used again", async () => {
    const { commits, release, build } = builder();
    const [one, two] = commits;
    const wrong = await build("new", one, { built: two });
    assert.equal(wrong.status, 1, wrong.out);
    assert.match(wrong.out, /Staged executable build mismatch/);
    assert.equal(existsSync(path.join(release("new", one), "deploy-release.json")), false);
    const right = await build("used", one);
    assert.equal(right.status, 0, right.out);
    writeFileSync(path.join(release("used", one), "harness.exe"), two);
    const again = await build("used", one);
    assert.equal(again.status, 1, again.out);
    assert.match(again.out, /Staged executable build mismatch/);
  });

  test("the next commit installs nothing again, and builds the frontend only when web/ has changed", async () => {
    const { commits, at, release, build, calls } = builder();
    for (const commit of commits) {
      const result = await build("releases", commit);
      assert.equal(result.status, 0, result.out);
      const modules = path.join(release("releases", commit), "bridge/claude/node_modules");
      assert.equal(lstatSync(modules).isSymbolicLink(), true);
      assert.equal(read(modules, "installed"), "yes");
      assert.equal(read(release("releases", commit), "web/dist/index.html"), "page");
    }
    assert.deepEqual(calls(), ["npm ci", "npm ci", "npm run", "cargo", "cargo"]);
    const cached = readdirSync(at("releases/.deps-cache")).map((name) => name.replace(/-[0-9a-f]{16}$/, ""));
    assert.deepEqual(cached.sort(), [
      ".lock-bridge-claude",
      ".lock-web",
      ".lock-web-dist",
      "bridge-claude",
      "web",
      "web-dist",
    ]);
  });
});

describe("the health of a new release", { concurrency: true }, () => {
  const [one, two] = ["a", "b"].map((digit) => digit.repeat(40));

  /** An instance that says it was built from `backend_commit`. */
  async function instance(t, backend_commit) {
    const asked = [];
    const server = createServer((request, response) => {
      asked.push(request.url);
      response.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit }));
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    return { port: server.address().port, asked };
  }

  test("the smoke check ends at a healthy instance with another build", async (t) => {
    const { port, asked } = await instance(t, two);
    const args = [path.join(scripts, "instance-smoke.mjs"), `${port}`, "unused.key", one];
    const error = await promisify(execFile)(process.execPath, args).catch((failed) => failed);
    assert.equal(error.code, 1);
    const said = error.stdout + error.stderr;
    assert.match(said, /Smoke failed at healthz: Backend build does not match requested release/);
    assert.deepEqual(asked, ["/healthz"]);
  });

  test("a dev build is healthy under its own build id, any other release only under its commit", {
    skip,
  }, async (t) => {
    const stamp = `${one.slice(0, 7)}-dev-20260101T000000`;
    const { port } = await instance(t, stamp);
    const start = (manifest) => {
      const release = tempFolder("minar build id-");
      writeFileSync(path.join(release, "deploy-release.json"), JSON.stringify(manifest));
      return runPowerShell(`${load("instance-tools.ps1")}${functionsOf("deploy.ps1", ["RunningKeeper", "WaitReleaseHealth"])}
        $Port = ${port}; $SmokeTimeoutSeconds = 60
        $started = [pscustomobject]@{process = (Get-Process -Id $PID); stderr = 'unused.err'}
        $null = WaitReleaseHealth $started ([pscustomobject]@{commit = '${one}'; release = ${quote(release)}})
        'HEALTHY'`);
    };
    const [dev, other] = await Promise.all([
      start({ commit: one, dev_stamp: stamp, dev_build: true }),
      start({ commit: one }),
    ]);
    assert.match(dev.out, /HEALTHY/);
    assert.notEqual(other.status, 0);
    assert.match(other.out, /Health build mismatch/);
  });
});
