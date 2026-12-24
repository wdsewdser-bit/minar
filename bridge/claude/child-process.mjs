import { execFile, spawn } from "node:child_process";

// The SDK and helper CLIs may be launched from a windowless Windows service.
const hidden = (options) => ({ ...options, windowsHide: true });
export function spawnHidden(executable, args, options) {
  return spawn(executable, args, hidden(options));
}
export function execFileHidden(executable, args, options, callback) {
  return execFile(executable, args, hidden(options), callback);
}
