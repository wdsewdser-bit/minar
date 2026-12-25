// What the tests of the scripts borrow from the machine.
import { once } from "node:events";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

const folders = [];

// At the very end, when everything that a test has started is gone. A process that has just ended can still hold its
// files for a moment on Windows.
process.on("exit", () => {
  for (const folder of folders) rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
});

/** A new folder in TEMP whose name starts with `prefix`. It goes when the test file is done. */
export function tempFolder(prefix) {
  const folder = realpathSync.native(mkdtempSync(join(tmpdir(), prefix)));
  folders.push(folder);
  return folder;
}

/** A port that nothing listens on. */
export async function freePort() {
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address();
  server.close();
  await once(server, "close");
  return port;
}
