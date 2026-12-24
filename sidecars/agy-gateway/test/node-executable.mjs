import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

// Runs the .mjs file next to itself with node, passing on arguments, stdio and the exit code.
const LAUNCHER = `
using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
static class Launcher {
  static int Main(string[] args) {
    string self = Process.GetCurrentProcess().MainModule.FileName;
    var all = new[] { Path.ChangeExtension(self, ".mjs") }.Concat(args).Select(a => "\\"" + a + "\\"");
    var start = new ProcessStartInfo(@"${process.execPath}", string.Join(" ", all)) { UseShellExecute = false };
    using (var child = Process.Start(start)) {
      child.WaitForExit();
      return child.ExitCode;
    }
  }
}`;

let launcher;

/**
 * Writes `source` as a program that can be started by its path alone, like the native programs the gateway
 * runs. Windows cannot start a script that way, so a small launcher is compiled there once per process.
 */
export function writeNodeExecutable(dir, name, source) {
  if (process.platform !== "win32") {
    const file = path.join(dir, name);
    fs.writeFileSync(file, `#!${process.execPath}\n${source}`, { mode: 0o755 });
    return file;
  }
  const file = path.join(dir, name + ".exe");
  fs.writeFileSync(path.join(dir, name + ".mjs"), source);
  if (launcher) {
    fs.writeFileSync(file, launcher);
    return file;
  }
  const code = path.join(dir, name + ".cs");
  fs.writeFileSync(code, LAUNCHER);
  execFileSync(
    "powershell.exe",
    [
      "-NoProfile",
      "-NonInteractive",
      "-Command",
      "Add-Type -Path $env:LAUNCHER_SOURCE -OutputAssembly $env:LAUNCHER_EXE -OutputType ConsoleApplication",
    ],
    { env: { ...process.env, LAUNCHER_SOURCE: code, LAUNCHER_EXE: file }, windowsHide: true },
  );
  launcher = fs.readFileSync(file);
  return file;
}
