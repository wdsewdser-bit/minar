import { execFile, spawn } from "node:child_process";

// The SDK and helper CLIs may be launched from a windowless Windows service.
const hidden = (options) => ({ ...options, windowsHide: true });
export function spawnHidden(executable, args, options) {
  return spawn(executable, args, hidden(options));
}
export function execFileHidden(executable, args, options, callback) {
  return execFile(executable, args, hidden(options), callback);
}

// pid -> { parent, started } on Linux and macOS. Empty where ps is missing or does not know these columns.
function processTable() {
  return new Promise((resolve) => {
    const options = { env: { ...process.env, LC_ALL: "C" }, maxBuffer: 1 << 24, timeout: 2000 };
    execFileHidden("ps", ["-A", "-o", "pid=,ppid=,lstart="], options, (error, stdout) => {
      const rows = error ? [] : stdout.matchAll(/^ *(\d+) +(\d+) +(.*\S)/gm);
      resolve(
        new Map(Array.from(rows, ([, pid, parent, started]) => [Number(pid), { parent: Number(parent), started }])),
      );
    });
  });
}

/**
 * Finds the processes below `pid` and returns a function that ends those which are still there. Look them up before
 * `pid` ends: afterwards nothing leads from it to them.
 */
export async function processesBelow(pid) {
  const before = await processTable();
  const below = new Set([pid]);
  for (let size = 0; size !== below.size; ) {
    size = below.size;
    for (const [child, { parent }] of before) if (below.has(parent)) below.add(child);
  }
  below.delete(pid);
  return async () => {
    const now = below.size ? await processTable() : new Map();
    for (const child of below) {
      if (now.get(child)?.started !== before.get(child).started) continue; // ended, or its number is in use again
      try {
        process.kill(child, "SIGKILL");
      } catch {
        /* ended in the meantime */
      }
    }
  };
}
