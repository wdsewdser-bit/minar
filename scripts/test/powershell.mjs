import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import path from "node:path";

export const scripts = path.dirname(import.meta.dirname);
export const repo = path.dirname(scripts);
export const powershell = process.env.PWSH || (process.platform === "win32" ? "powershell.exe" : "pwsh");

/** The commit that is checked out: the scripts take a hash, no name. */
export const headCommit = () => execFileSync("git", ["rev-parse", "HEAD"], { cwd: repo, encoding: "utf8" }).trim();

/** A PowerShell string literal. */
export const quote = (text) => `'${text.replaceAll("'", "''")}'`;

/** PowerShell code that loads a script of functions, for example "instance-tools.ps1". */
export const load = (file) => `. ${quote(path.join(scripts, file))}\n`;

/** PowerShell code that defines functions exactly as `file` contains them, without running the script itself. They find
 * the files next to it as usual. */
export const functionsOf = (file, names) => `
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile(${quote(path.join(scripts, file))}, [ref]$null, [ref]$parseErrors)
if ($parseErrors.Count) { throw $parseErrors[0] }
foreach ($name in @(${names.map(quote).join(", ")})) {
  $found = $ast.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
  if (!$found) { throw "${file} does not define $name" }
  Invoke-Expression $found.Extent.Text.Replace('$PSScriptRoot', ${quote(quote(scripts))})
}
`;

/** The time limit only ends a hang: a busy machine can need more than ten times as long as an idle one. */
async function start(args, { cwd = repo, env = {}, timeout = 120_000 } = {}) {
  const child = spawn(powershell, ["-NoProfile", "-NonInteractive", ...args], {
    cwd,
    env: { ...process.env, ...env },
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
    timeout,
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

/** Runs code with the strictness of the deploy scripts. Does not block, so a test can serve requests meanwhile. */
export function runPowerShell(code, options) {
  const strict = `$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; Set-StrictMode -Version Latest\n${code}`;
  return start(
    ["-OutputFormat", "Text", "-EncodedCommand", Buffer.from(strict, "utf16le").toString("base64")],
    options,
  );
}

/** Runs a script as a user does. A variable that is undefined in `env` is not set. */
export const runScript = (file, args = [], options = {}) =>
  start(["-ExecutionPolicy", "Bypass", "-File", path.join(scripts, file), ...args], options);

/** Like `runPowerShell`, but the code must succeed. Returns its standard output. */
export async function powerShellOutput(code, options) {
  const result = await runPowerShell(code, options);
  assert.equal(result.status, 0, result.out);
  return result.stdout;
}
