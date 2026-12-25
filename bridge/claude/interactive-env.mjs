import fs from "node:fs";
import path from "node:path";
import { spawnHidden } from "./child-process.mjs";

export const INTERACTIVE_LOGIN =
  '$env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"; claude auth login';
export const INTERACTIVE_TRUST = '$env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"; claude';

export function ptyError(code, message) {
  return Object.assign(new Error(message), { code });
}

export function isolatedClaudeDir(env = process.env) {
  const profile = env.USERPROFILE;
  if (!profile || !path.isAbsolute(profile))
    throw ptyError(
      "PTY_PROFILE_UNAVAILABLE",
      "USERPROFILE must be an absolute path for the isolated Claude CLI profile",
    );
  const dir = path.join(profile, ".harness", "claude-cli");
  for (const candidate of [path.dirname(dir), dir]) {
    const stat = fs.lstatSync(candidate, { throwIfNoEntry: false });
    if (stat && (!stat.isDirectory() || stat.isSymbolicLink()))
      throw ptyError(
        "PTY_PROFILE_UNSAFE",
        "The isolated Claude CLI profile must be a real directory (not a link or junction)",
      );
  }
  return dir;
}

export function interactiveEnv(lean = {}, inherited = process.env) {
  const env = Object.fromEntries(
    Object.entries(inherited).filter(
      ([key]) => !/^(CLAUDE|ANTHROPIC|MCP_|HARNESS_PTY_|FORCE_PROMPT_CACHING_5M$)/i.test(key),
    ),
  );
  return { ...env, ...lean, CLAUDE_CONFIG_DIR: isolatedClaudeDir(inherited), DISABLE_NONESSENTIAL_MODEL_CALLS: "1" };
}

export function resolvePtyPython(env = process.env) {
  const key = Object.keys(env).find((k) => k.toUpperCase() === "PATH");
  for (const directory of (env[key] ?? "").split(path.delimiter)) {
    if (!path.isAbsolute(directory)) continue;
    const executable = path.join(directory, "python.exe");
    if (fs.existsSync(executable)) return executable;
  }
  return null;
}

export async function checkPtyPython({ env, cwd, timeoutMs = 4000, spawn = spawnHidden }) {
  const executable = resolvePtyPython(env);
  if (!executable) return false;
  return new Promise((resolve) => {
    const child = spawn(executable, ["-I", "--version"], { env, cwd, stdio: "ignore", shell: false });
    const timer = setTimeout(() => {
      child.kill();
      resolve(false);
    }, timeoutMs);
    child.once("error", () => {
      clearTimeout(timer);
      resolve(false);
    });
    child.once("exit", (code) => {
      clearTimeout(timer);
      resolve(code === 0);
    });
  });
}
