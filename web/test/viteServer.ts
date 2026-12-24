import { rmSync } from "node:fs";
import { type InlineConfig, createServer as start } from "vite";

let count = 0;

/** Test files run at the same time. With one shared node_modules/.vite they replace each other's cache and fail at random on Windows. */
export async function createServer(config: InlineConfig) {
  const server = await start({ cacheDir: `node_modules/.vite-test/${process.pid}-${++count}`, ...config });
  process.on("exit", () => {
    try {
      rmSync(server.config.cacheDir, { recursive: true, force: true });
    } catch {
      /* still in use; no later run reads it */
    }
  });
  return server;
}
