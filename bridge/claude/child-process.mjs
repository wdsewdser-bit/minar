import { ChildProcess, execFile, spawn } from "node:child_process";
import path from "node:path";

// The SDK and helper CLIs may be launched from a windowless Windows service.
const hidden = (options) => ({ ...options, windowsHide: true });
export function spawnHidden(executable, args, options) {
  return spawn(executable, args, hidden(options));
}
export function execFileHidden(executable, args, options, callback) {
  return execFile(executable, args, hidden(options), callback);
}

/** Whether no process has this number any more. EPERM means that one is running under another account. */
export function hasEnded(pid) {
  if (!Number.isSafeInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return false;
  } catch (error) {
    return error.code === "ESRCH";
  }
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

function spawnTaskkill(pid) {
  // By its full path: Windows would look in the current directory first, which is the user's workspace.
  const taskkill = path.join(process.env.SystemRoot || "C:\\Windows", "System32", "taskkill.exe");
  return spawnHidden(taskkill, ["/PID", String(pid), "/T", "/F"], {
    shell: false,
    stdio: "ignore",
  });
}

/**
 * Ends the CLI and everything it started, and waits until the CLI is really gone. On Linux and macOS it may end by
 * itself first; after the grace period it is killed with a warning.
 *
 * `owns` says whether the caller may still touch the child: a stop or a newer turn takes it over.
 */
export async function terminateChild(
  child,
  { owns = () => true, taskkill = spawnTaskkill, graceMs = 1000, warn = () => {} } = {},
) {
  if (!child) return { exited: true, forced: false };
  const alreadyExited = () => Boolean(child._bridgeExited || child.exitCode != null || child.signalCode != null);
  const windowsTree = process.platform === "win32" && Number.isInteger(child.pid) && child.pid > 0;
  if (!windowsTree && alreadyExited()) return { exited: true, forced: false };

  let onExit;
  const waitExit = new Promise((resolve) => {
    onExit = () => resolve(true);
    child.once?.("close", onExit);
    child.once?.("exit", onExit);
    if (alreadyExited()) onExit();
  });
  const wait = async (promise, ms) => {
    let timer;
    try {
      return await Promise.race([
        promise,
        new Promise((resolve) => {
          timer = setTimeout(() => resolve(false), ms);
        }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  };
  let endRest;
  try {
    if (windowsTree) {
      // First termination is a direct, shell-free taskkill /T /F.
      try {
        const tk = taskkill(child.pid);
        await wait(
          new Promise((resolve) => {
            tk.once("close", resolve);
            tk.once("error", resolve);
          }),
          1000,
        );
        if (!owns()) return { exited: false, stale: true };
      } catch {
        /* Exit confirmation below remains mandatory. */
      }
    } else {
      if (child instanceof ChildProcess && child.pid) endRest = await processesBelow(child.pid);
      if (!owns()) return { exited: false, stale: true };
      try {
        child.kill?.();
      } catch {
        /* confirm below */
      }
      const exited = await wait(waitExit, Math.max(10, graceMs));
      if (!owns()) return { exited: false, stale: true };
      if (exited || alreadyExited()) return { exited: true, forced: false };
      warn("CHILD_KILL_TIMEOUT_FORCE_TREE", "Child did not exit in the grace period; forcing termination", {
        pid: child.pid ?? null,
      });
      try {
        child.kill?.("SIGKILL");
      } catch {
        /* confirm below */
      }
    }
    const exited = await wait(waitExit, 300);
    if (!owns()) return { exited: false, stale: true };
    if (!exited && !alreadyExited()) {
      warn(
        "CHILD_FORCE_KILL_UNCONFIRMED",
        "Child exit could not be confirmed after force kill; retaining process handle",
        { pid: child.pid ?? null },
      );
    }
    return { exited: Boolean(exited || alreadyExited()), forced: true };
  } finally {
    child.off?.("close", onExit);
    child.off?.("exit", onExit);
    await endRest?.();
  }
}
