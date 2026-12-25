// The real publisher of -WebOnly with a real git repository; only npm and the serving brain are fakes.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { describe, test } from "node:test";
import { load, powerShellOutput, quote } from "./powershell.mjs";
import { tempFolder } from "./resources.mjs";

const overlay = "c".repeat(32);

function fixture() {
  const root = tempFolder("minar web only-");
  const repository = path.join(root, "repo");
  mkdirSync(path.join(repository, "web"), { recursive: true });
  const git = (...args) =>
    execFileSync("git", ["-C", repository, "-c", "user.name=Test", "-c", "user.email=test@example.com", ...args], {
      encoding: "utf8",
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
  git("init", "--quiet");
  writeFileSync(path.join(repository, "web", "package-lock.json"), "{}");
  const live = path.join(root, "home", "web-only", "8787", overlay);
  return {
    live,
    /** What npm was asked to do. */
    npm: () => readFileSync(path.join(root, "npm.log"), "utf8"),
    /** Commits one changed file and returns the commit. */
    commit(file, content) {
      writeFileSync(path.join(repository, file), content);
      git("add", ".");
      git("commit", "--quiet", "-m", file);
      return git("rev-parse", "HEAD");
    },
    pointer: () => readFileSync(path.join(live, "current"), "utf8"),
    /** `Publish-WebOnly $commit $owner` with a brain that serves the overlay as the server does. Returns what the code passes to `Result`. */
    async run(code) {
      const out = await powerShellOutput(
        `${load("deploy-web-only.ps1")}
$Repo = ${quote(repository)}
$HarnessHome = ${quote(path.join(root, "home"))}
$ReleaseRoot = ${quote(path.join(root, "releases"))}
$Port = 8787
$Utf8 = New-Object Text.UTF8Encoding($false)
$overlay = '${overlay}'
$badMarker = $false
$owner = [pscustomobject]@{brain_id=701; descriptor=[pscustomobject]@{commit=('a' * 40)}}
$RunId = 'fixture'
function Log([string]$Message) {}
function Result { process { Write-Host "=> $(if ($_ -is [string]) { $_ } else { $_ | ConvertTo-Json -Compress })" } }
function RunningKeeper($Owner) { return $true }
function Get-WebOnlyHealth($Owner) {
    $frontend = $Owner.descriptor.commit
    $pointer = Join-Path ${quote(live)} 'current'
    if (Test-Path -LiteralPath $pointer) {
        $dist = Join-Path ${quote(path.join(live, "builds"))} ([IO.File]::ReadAllText($pointer))
        $frontend = ([IO.File]::ReadAllText((Join-Path $dist 'build-info.json')) | ConvertFrom-Json).web_commit
    }
    [pscustomobject]@{backend_commit=$Owner.descriptor.commit; frontend_commit=$frontend; frontend_overlay_id=$script:overlay}
}
function Native([string]$Program, [string[]]$Arguments) {
    if ($Program -ceq 'git') {
        & git @Arguments 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "git failed: $Arguments" }
        return
    }
    if ($Program -cne 'npm.cmd') { throw "unexpected program: $Program" }
    [IO.File]::AppendAllText(${quote(path.join(root, "npm.log"))}, "$($Arguments[2])\`n")
    if ($Arguments[2] -ceq 'ci') {
        $null = New-Item -Force "$($Arguments[1])/node_modules/installed"
        return
    }
    if (!(Test-Path "$($Arguments[1])/node_modules/installed")) { throw 'npm run without dependencies' }
    # Like vite.config.ts: the commit is compiled into the script and written to the marker.
    $built = (& git -C $Arguments[1] rev-parse HEAD).Trim()
    $assets = Join-Path $Arguments[1] 'dist/assets'
    $null = [IO.Directory]::CreateDirectory($assets)
    [IO.File]::WriteAllText((Join-Path $Arguments[1] 'dist/index.html'), "main-$built.js")
    [IO.File]::WriteAllText((Join-Path $assets "main-$built.js"), $built)
    if ($script:badMarker) { $built += '-dirty' }
    [IO.File]::WriteAllText((Join-Path $Arguments[1] 'dist/build-info.json'), "{\`"web_commit\`":\`"$built\`"}")
}
$ErrorActionPreference = 'Continue' # git writes progress to stderr
${code}`,
      );
      return [...out.matchAll(/^=> (.*?)\r?$/gm)].map((line) => line[1]);
    },
  };
}

describe("deploy.ps1 -WebOnly", { concurrency: true, skip: process.platform !== "win32" }, () => {
  test("publishing a frontend switches to it and keeps the files of open pages", async () => {
    const site = fixture();
    const first = site.commit("web/app.ts", "1");
    const second = site.commit("web/app.ts", "2");
    const [one, two] = await site.run(`Publish-WebOnly ${first} $owner | Result
Publish-WebOnly ${second} $owner | Result`);
    assert.deepEqual(JSON.parse(one), { frontend_commit: first, backend_commit: "a".repeat(40), brain_pid: 701 });
    assert.equal(JSON.parse(two).frontend_commit, second);
    assert.equal(site.pointer(), second);
    assert.equal(site.npm(), "ci\nrun\nrun\n", "the second build uses the dependencies of the first");
    assert.deepEqual(
      readdirSync(path.join(site.live, "assets")).sort(),
      [`main-${first}.js`, `main-${second}.js`].sort(),
    );
    assert.deepEqual(readdirSync(site.live).sort(), ["assets", "builds", "current"], "no temporary files stay behind");
  });

  test("a cached build keeps the commit compiled into its script", async () => {
    const site = fixture();
    const built = site.commit("web/app.ts", "1");
    const sameFrontend = site.commit("server.rs", "2");
    const [published, again] = await site.run(`$null = Publish-WebOnly ${built} $owner
Publish-WebOnly ${sameFrontend} $owner | Result
Publish-WebOnly ${sameFrontend} $owner | Result`);
    const dist = path.join(site.live, "builds", site.pointer());
    const script = readFileSync(
      path.join(site.live, "assets", readFileSync(path.join(dist, "index.html"), "utf8")),
      "utf8",
    );
    assert.equal(site.npm(), "ci\nrun\n", "the second commit reuses the build");
    assert.equal(site.pointer(), sameFrontend);
    assert.equal(script, built);
    assert.equal(
      JSON.parse(readFileSync(path.join(dist, "build-info.json"), "utf8")).web_commit,
      script,
      "the page compares its own commit with this one and warns when they differ",
    );
    assert.equal(JSON.parse(published).frontend_commit, script);
    assert.equal(again, published);
  });

  test("a wrong build or a replaced brain leaves the current frontend alone", async () => {
    const site = fixture();
    const current = site.commit("web/app.ts", "1");
    const next = site.commit("web/app.ts", "2");
    const [wrongBuild, replacedBrain] = await site.run(`$null = Publish-WebOnly ${current} $owner
$badMarker = $true
try { $null = Publish-WebOnly ${next} $owner; 'published' | Result } catch { $_.Exception.Message | Result }
$badMarker = $false
$build = \${function:Native}
function Native([string]$Program, [string[]]$Arguments) {
    & $build $Program $Arguments
    if ($Arguments[2] -ceq 'run') { $script:overlay = 'd' * 32 }
}
try { $null = Publish-WebOnly ${next} $owner; 'published' | Result } catch { $_.Exception.Message | Result }`);
    assert.equal(wrongBuild, `Web build mismatch: expected ${next}, got ${next}-dirty`);
    assert.match(replacedBrain, /^Serving brain changed during build/);
    assert.equal(site.pointer(), current);
    assert.equal(existsSync(path.join(site.live, "builds", current, "index.html")), true);
  });
});
