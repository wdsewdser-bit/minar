// 启动时清掉上次异常退出留下的令牌临时文件 / On start, remove token temp files left by a run that died before its own cleanup.
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";

// harness-claude-pty-<bridge pid>-XXXXXX/ is ours; harness-claude-mcp-<host pid>-<session>.json is written by the Rust host.
const OWNED = /^harness-claude-(?:pty-(\d+)-[^-]+|mcp-(\d+)-.+\.json)$/;
// The CLI reads its config only while it starts, so an older file of an exited owner has no reader left.
const MIN_AGE_MS = 10 * 60_000;

function exited(pid) {
  try {
    process.kill(pid, 0);
    return false;
  } catch (error) {
    return error.code === "ESRCH"; // EPERM means it is running under another account.
  }
}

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
        !exited(Number(pty ?? mcp))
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
