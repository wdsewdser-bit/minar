// Offline-testable ownership guards for the opt-in live smoke.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export function computeClaudeProjectSlug(cwd) {
  return path.resolve(cwd).replace(/[^a-zA-Z0-9]/g, "-");
}

export async function withDefaultClaudeLogin(run, { env = process.env, home = os.homedir() } = {}) {
  const keys = ["CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY"];
  const saved = keys.map((key) => [key, env[key]]);
  for (const key of keys) delete env[key];
  // Both authentication and cleanup derive from this default directory.
  const configDir = path.join(home, ".claude");
  try {
    return await run({ configDir, env: { ...env } });
  } finally {
    for (const [key, value] of saved) {
      if (value === undefined) delete env[key];
      else env[key] = value;
    }
  }
}

export function createSmokeCleanup({ cwd, configDir }) {
  const projectsRoot = path.join(configDir, "projects");
  const projectDir = path.join(projectsRoot, computeClaudeProjectSlug(cwd));
  const before = new Set(fs.existsSync(projectDir) ? fs.readdirSync(projectDir) : []);
  const outputSessionIds = new Set();
  const recordOutput = (ev) => {
    if (ev.event !== "stream_message" && ev.event !== "turn_completed") return;
    const id = ev.data?.session_id;
    if (typeof id === "string" && /^[a-zA-Z0-9-]+$/.test(id)) outputSessionIds.add(id);
  };
  const cleanup = () => {
    if (!fs.existsSync(projectDir) || fs.lstatSync(projectDir).isSymbolicLink()) return;
    for (const id of outputSessionIds) {
      const filename = id + ".jsonl";
      // Neither artifact may predate this run, even in a colliding slug bucket.
      if (before.has(filename) || before.has(id)) continue;
      const transcript = path.join(projectDir, filename);
      if (!fs.existsSync(transcript)) continue;
      const stat = fs.lstatSync(transcript);
      if (!stat.isFile() || stat.isSymbolicLink()) continue;
      let rows;
      try {
        rows = fs.readFileSync(transcript, "utf8").split(/\r?\n/).filter(Boolean).map(JSON.parse);
      } catch {
        continue;
      }
      const cwdRows = rows.filter((row) => Object.hasOwn(row, "cwd"));
      if (!cwdRows.length || cwdRows.some((row) => row.cwd !== cwd)) continue;
      if (
        rows.some(
          (row) => (row.sessionId != null && row.sessionId !== id) || (row.session_id != null && row.session_id !== id),
        )
      )
        continue;
      const attached = path.join(projectDir, id);
      if (fs.existsSync(attached)) {
        const dirStat = fs.lstatSync(attached);
        if (dirStat.isSymbolicLink() || !dirStat.isDirectory()) continue;
        fs.rmSync(attached, { recursive: true, force: true });
      }
      fs.unlinkSync(transcript);
    }
    // Never recursively remove a shared slug bucket. rmdir fails closed if not empty.
    try {
      fs.rmdirSync(projectDir);
    } catch (err) {
      if (!["ENOTEMPTY", "EEXIST", "ENOENT"].includes(err.code)) throw err;
    }
  };
  return { projectDir, recordOutput, cleanup };
}
