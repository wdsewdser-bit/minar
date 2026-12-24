// Evaluate isolated script fragments; no deployment, process inspection or deletion.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import test from "node:test";
import { fileURLToPath } from "node:url";

test("disk-check defaults to the release build cache and continues after one failed removal", () => {
  const script = fileURLToPath(new URL("./disk-check.ps1", import.meta.url));
  const code = `$ErrorActionPreference = 'Stop'
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:PLAN_SCRIPT,[ref]$null,[ref]$errors)
if ($errors) { throw $errors[0] }
$firstFunction = $ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst]},$true)
$init = [scriptblock]::Create($ast.Extent.Text.Substring(0,$firstFunction.Extent.StartOffset) + ' @($TargetDir,$ReleasesDir,$TmpDir,$RunsDir)')
$env:HARNESS_HOME = Join-Path $PWD 'test-home'
$env:HARNESS_RELEASE_ROOT = $env:CARGO_TARGET_DIR = $null
$paths = & $init
if ($paths[0] -ne (Join-Path (Join-Path $env:HARNESS_HOME 'releases') '.cargo-target')) { throw $paths[0] }
$env:HARNESS_RELEASE_ROOT = Join-Path $PWD 'stage'
if ((& $init)[0] -ne (Join-Path $env:HARNESS_RELEASE_ROOT '.cargo-target')) { throw 'release override ignored' }
$env:CARGO_TARGET_DIR = 'target-override'
$env:HARNESS_TMP_ROOT = 'tmp-override'
$env:HARNESS_RUNS_ROOT = 'runs-override'
$paths = & $init
if ($paths[0] -ne 'target-override' -or $paths[2] -ne 'tmp-override' -or $paths[3] -ne 'runs-override') { throw 'env ignored' }
$loop = $ast.Find({param($n) $n -is [Management.Automation.Language.ForEachStatementAst] -and $n.Condition.Extent.Text -match 'Get-ReleasePlan'},$true)
if (!$loop) { throw 'release loop missing' }
$seen = [Collections.Generic.List[string]]::new()
function Get-ReleasePlan { foreach ($name in 'busy','next') { [pscustomobject]@{Eligible=$true;Path=$name} } }
function Remove-Item { param($LiteralPath,[switch]$Recurse,[switch]$Force,$ErrorAction)
    $seen.Add($LiteralPath)
    if ($LiteralPath -eq 'busy') { throw 'in use' }
}
function Invoke-MockCleanup {
    [CmdletBinding(SupportsShouldProcess=$true)]param()
    $Clean = $true
    Invoke-Expression $loop.Extent.Text
}
Invoke-MockCleanup -WarningVariable warnings
if (($seen -join ',') -ne 'busy,next' -or "$warnings" -notmatch 'in use') { throw 'expected warning and continuation' }
`;
  const result = spawnSync(
    process.platform === "win32" ? "powershell.exe" : "pwsh",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { env: { ...process.env, PLAN_SCRIPT: script }, encoding: "utf8" },
  );
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
});

test("cleanup excludes recorded rollback, current, keeper and newest N", () => {
  const script = fileURLToPath(new URL("./disk-check.ps1", import.meta.url));
  const code = `$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$ast = [Management.Automation.Language.Parser]::ParseFile($env:PLAN_SCRIPT,[ref]$null,[ref]$null)
foreach ($fn in $ast.FindAll({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -in @('Add-ReleaseReference','Add-RecordedReleases','Get-ReleasePlan')},$true)) { Invoke-Expression $fn.Extent.Text }
$rows = @(1..6 | ForEach-Object { [pscustomobject]@{Name="$_"; FullName=(Join-Path $PWD "$_"); CreationTimeUtc=$_; Attributes=16} })
$refs = @{}
Add-RecordedReleases $refs ([pscustomobject]@{current=@{release=$rows[0].FullName};previous=@{release=$rows[1].FullName}} | ConvertTo-Json | ConvertFrom-Json) 'state'
Add-RecordedReleases $refs ([pscustomobject]@{previous_brain_release=$rows[2].FullName}) 'keeper'
$plan = @(Get-ReleasePlan $rows $refs 2)
$eligible = @($plan | Where-Object Eligible)
if ($plan.Count -ne 6 -or $eligible.Count -ne 1 -or $eligible[0].Path -ne $rows[3].FullName) { throw ($plan | ConvertTo-Json) }
`;
  const result = spawnSync(
    process.platform === "win32" ? "powershell.exe" : "pwsh",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { env: { ...process.env, PLAN_SCRIPT: script }, encoding: "utf8" },
  );
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
});
