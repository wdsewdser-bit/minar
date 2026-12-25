// The copies of a transcript from before a strip.

import crypto from "node:crypto";
import path from "node:path";
import { removeQuietly } from "./files.mjs";

const NAME = /^(.+)\.bak-\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z-[0-9a-f]{6}$/;
const KEPT = 3;
const WEEK_MS = 7 * 24 * 3_600_000;

/** Without a directory the copy goes beside the transcript. */
export function writeBackup(filePath, text, { backupDir, fsOps }) {
  if (backupDir) fsOps.mkdirSync(backupDir, { recursive: true, mode: 0o700 });
  const time = new Date().toISOString().replace(/[:.]/g, "-");
  const name = `${path.basename(filePath)}.bak-${time}-${crypto.randomBytes(3).toString("hex")}`;
  const backupPath = path.join(backupDir || path.dirname(filePath), name);
  fsOps.writeFileSync(backupPath, text, { encoding: "utf8", mode: 0o600 });
  return backupPath;
}

/** The three newest backups of a transcript stay. Those of other transcripts go after a week. */
export function removeOldBackups(filePath, backupPath, fsOps) {
  const transcript = path.basename(filePath);
  const [beside, dir] = [path.dirname(filePath), path.dirname(backupPath)];
  removeFrom(dir, { transcript, kept: KEPT, fsOps });
  // Older versions left all of them beside the transcripts.
  if (path.relative(beside, dir)) removeFrom(beside, { transcript, kept: 0, fsOps });
}

function removeFrom(dir, { transcript, kept, fsOps }) {
  const own = [];
  for (const name of fsOps.readdirSync(dir)) {
    const source = NAME.exec(name)?.[1];
    if (source === transcript) own.push(name);
    else if (source && isOlderThanAWeek(path.join(dir, name), fsOps)) removeQuietly(path.join(dir, name), fsOps);
  }
  // The names contain the time, so the oldest come first.
  for (const name of own.sort().slice(0, Math.max(0, own.length - kept))) removeQuietly(path.join(dir, name), fsOps);
}

function isOlderThanAWeek(file, fsOps) {
  try {
    return Date.now() - fsOps.statSync(file).mtimeMs > WEEK_MS;
  } catch {
    return false; // another bridge has just removed it
  }
}
