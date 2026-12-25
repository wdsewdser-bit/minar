// 启动时清掉上次异常退出留下的令牌临时文件 / On start, remove token temp files left by a run that died before its own cleanup.
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { hasEnded } from "./child-process.mjs";

/**
 * Where the server keeps its files (crates/process/src/home.rs). Null for a relative path: the server counts it from its
 * own directory, and a bridge runs in the workspace of the user.
 */
export function harnessHome() {
  const home = process.env.HARNESS_HOME || path.join(os.homedir(), ".harness");
  return path.isAbsolute(home) ? home : null;
}

/** The directory for the copies of transcripts. Only the server sets this variable: a test or a manual run has none. */
export function transcriptBackupDir() {
  const home = process.env.HARNESS_CLAUDE_CHANNEL && harnessHome();
  return home ? path.join(home, "tmp", "claude-transcripts") : null;
}

// harness-claude-pty-<bridge pid>-XXXXXX/ is ours; harness-claude-mcp-<host pid>-<session>.json is written by the Rust host.
const OWNED = /^harness-claude-(?:pty-(\d+)-[^-]+|mcp-(\d+)-.+\.json)$/;
// The CLI reads its config only while it starts, so an older file of an exited owner has no reader left.
const MIN_AGE_MS = 10 * 60_000;

/** Removes only entries whose owner process is gone; a live or reused pid, a link or any other name stays. */
export async function sweepTokenFiles(dir = os.tmpdir()) {
  const removed = [];
  for (const name of await fs.readdir(dir).catch(() => [])) {
    const [, pty, mcp] = OWNED.exec(name) ?? [];
    if (!pty && !mcp) continue;
    try {
      const file = path.join(dir, name);
      const stat = await fs.lstat(file);
      if (
        !(pty ? stat.isDirectory() : stat.isFile()) ||
        Date.now() - stat.mtimeMs < MIN_AGE_MS ||
        !hasEnded(Number(pty ?? mcp))
      )
        continue;
      await fs.rm(file, { recursive: Boolean(pty) });
      removed.push(name);
    } catch {
      /* Another bridge may be sweeping too; the next start retries. */
    }
  }
  return removed;
}
