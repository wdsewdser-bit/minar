import { realpathSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

function realPath(file) {
  try {
    return realpathSync.native(file);
  } catch {
    return path.resolve(file); // some virtual drives cannot resolve a path
  }
}

// Whether Node was started with this module as its script. Node resolves links for import.meta.url
// but keeps process.argv[1] as the caller wrote it, so both sides are resolved here.
export function isMain(moduleUrl) {
  const script = process.argv[1];
  return Boolean(script) && realPath(script) === realPath(fileURLToPath(moduleUrl));
}
