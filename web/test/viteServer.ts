import { rmSync } from "node:fs";
import { after } from "node:test";
import { type InlineConfig, createServer as start } from "vite";
import solid from "vite-plugin-solid";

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

/** Compiles source files for this test file and nobody else: no port, no reload, closed after the last test. */
export async function moduleServer(config: InlineConfig) {
  const vite = await createServer({
    configFile: false,
    server: { middlewareMode: true, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    appType: "custom",
    ...config,
  });
  after(() => vite.close());
  return { vite, load: (path: string) => vite.ssrLoadModule(path) };
}

/** Loads components for `renderToString`: the HTML of one state, without events or later updates. */
export const ssrServer = () => moduleServer({ plugins: [solid({ ssr: true })] });

/** Solid's browser build, so signals, memos and effects run as they do on the page. */
export const reactiveServer = (plugins: InlineConfig["plugins"] = [solid({ ssr: false })]) =>
  moduleServer({
    plugins,
    resolve: { conditions: ["browser"] },
    ssr: { resolve: { conditions: ["browser"], externalConditions: ["browser"] }, noExternal: ["solid-js"] },
  });
