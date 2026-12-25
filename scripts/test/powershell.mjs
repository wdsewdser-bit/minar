// Runs the PowerShell scripts, or single functions of them, in tests.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { readdirSync } from "node:fs";
import path from "node:path";

export const scripts = path.dirname(import.meta.dirname);
export const repo = path.dirname(scripts);
const powershell = process.env.PWSH || "powershell.exe";
const libraryFiles = readdirSync(path.join(scripts, "deploy/lib")).map((name) => "deploy/lib/" + name);

/** The options of a test that starts PowerShell: these scripts exist for Windows only. */
export const windowsOnly = { skip: process.platform !== "win32" && "needs Windows PowerShell" };

/** The commit that the working tree is based on. */
export const headCommit = () => execFileSync("git", ["rev-parse", "HEAD"], { cwd: repo, encoding: "utf8" }).trim();

/** A PowerShell string literal. */
export const quote = (text) => `'${text.replaceAll("'", "''")}'`;

/** PowerShell code that loads a script of functions, for example "deploy/lib/instance.ps1". */
export const load = (file) => `. ${quote(path.join(scripts, file))}\n`;

/** PowerShell code that parses a script into the variable `$ast` without running it. */
export const parse = (file) => `
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile(${quote(path.join(scripts, file))}, [ref]$null, [ref]$parseErrors)
if ($parseErrors.Count) { throw $parseErrors[0] }
`;

/**
 * PowerShell code that defines functions exactly as `file` or deploy/lib contains them, without running the script. What
 * a test does not name stays undefined, so code that stops a process or changes the registry fails instead of doing it.
 */
export const functionsOf = (file, names) => `
$library = @(foreach ($path in @(${[file, ...libraryFiles].map((name) => quote(path.join(scripts, name))).join(", ")})) {
  @{ directory = Split-Path -Parent $path; tree = [Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$null) }
})
foreach ($name in @(${names.map(quote).join(", ")})) {
  $found = $null
  foreach ($part in $library) {
    $found = $part.tree.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if ($found) { break }
  }
  if (!$found) { throw "${file} does not define $name" }
  Invoke-Expression $found.Extent.Text.Replace('$PSScriptRoot', "'" + $part.directory.Replace("'", "''") + "'")
}
`;

/**
 * Starts PowerShell and collects its output. Does not block, so a test can serve requests meanwhile.
 * The time limit only ends a hang: a busy machine can need more than ten times as long as an idle one.
 */
async function run(args, { cwd = repo, env = process.env, timeout = 120_000 } = {}) {
  const child = spawn(powershell, ["-NoProfile", "-NonInteractive", ...args], {
    cwd,
    env,
    timeout,
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const output = { stdout: "", stderr: "" };
  for (const name of ["stdout", "stderr"])
    child[name].setEncoding("utf8").on("data", (text) => {
      output[name] += text;
    });
  const [status, signal] = await once(child, "close");
  assert.equal(signal, null, `PowerShell was stopped after ${timeout / 1000} s:\n${output.stdout}${output.stderr}`);
  return { status, ...output, out: output.stdout + output.stderr };
}

/** Runs one of the scripts with arguments, as a user does. */
export const runScript = (file, args, options) =>
  run(["-ExecutionPolicy", "Bypass", "-File", path.join(scripts, file), ...args], options);

/**
 * Runs code with the strictness of the deploy scripts. PowerShell alone would report an error as XML, and end with 1
 * when the last statement caught one.
 */
export function runPowerShell(code, options) {
  const strict = `
$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; Set-StrictMode -Version Latest
try {
${code}
} catch { [Console]::Error.WriteLine($_); [Console]::Error.WriteLine($_.ScriptStackTrace); exit 1 }
exit 0`;
  return run(["-EncodedCommand", Buffer.from(strict, "utf16le").toString("base64")], options);
}

/** Like `runPowerShell`, but the code must succeed. Returns its standard output. */
export async function powerShellOutput(code, options) {
  const result = await runPowerShell(code, options);
  assert.equal(result.status, 0, result.out);
  return result.stdout;
}
