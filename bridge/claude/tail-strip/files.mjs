// How the files of a strip are replaced and removed.

import crypto from "node:crypto";
import path from "node:path";

export function removeQuietly(file, fsOps) {
  try {
    fsOps.unlinkSync(file);
  } catch {
    /* gone already, or somebody else is reading it */
  }
}

/**
 * Puts the text in the place of a file through a temporary file beside it, so that the file is always complete. The new
 * file has the permissions of the old one.
 */
export function replaceFile(filePath, text, { fsOps, kind, beforeRename }) {
  const unique = `${process.pid}-${crypto.randomBytes(4).toString("hex")}`;
  const tmpPath = path.join(path.dirname(filePath), `.${path.basename(filePath)}.${kind}-${unique}`);
  try {
    fsOps.writeFileSync(tmpPath, text, { encoding: "utf8", mode: 0o600 });
    fsOps.chmodSync(tmpPath, fsOps.statSync(filePath).mode & 0o777);
    beforeRename?.(tmpPath);
    fsOps.renameSync(tmpPath, filePath);
  } catch (error) {
    removeQuietly(tmpPath, fsOps);
    throw error;
  }
}
