import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { after } from "node:test";

const directories = [];
// Not at the end of each test: a test may still have to close a database in its directory.
after(() => {
  for (const directory of directories) rmSync(directory, { recursive: true, force: true, maxRetries: 5 });
});

/** An empty directory that is deleted when the test file ends. */
export function tempDir(name) {
  const directory = mkdtempSync(path.join(tmpdir(), `minar-${name}-`));
  directories.push(directory);
  return directory;
}
