import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import type { ClientRequest, IncomingMessage } from "node:http";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import { defineConfig, type ProxyOptions } from "vite";
import solidPlugin from "vite-plugin-solid";

let commit = "unknown";
try {
  commit = execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: fileURLToPath(new URL("..", import.meta.url)),
    encoding: "utf8",
  }).trim();
  if (
    execFileSync("git", ["status", "--porcelain", "--untracked-files=no"], {
      cwd: fileURLToPath(new URL("..", import.meta.url)),
      encoding: "utf8",
    }).trim()
  )
    commit += "-dirty";
} catch {}

const { version } = JSON.parse(readFileSync(new URL("./package.json", import.meta.url), "utf8"));

// Backend behind the dev server, by default the local running service.
const backend = new URL(process.env.HARNESS_DEV_TARGET || "http://127.0.0.1:8787");
// The backend matches Host/Origin exactly and local entry needs no key: rewrite for this machine only, refuse others.
const asLocal: ProxyOptions["configure"] = (proxy) => {
  const rewrite = (out: ClientRequest, req: IncomingMessage) => {
    if (!["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(req.socket.remoteAddress ?? "")) {
      out.setHeader("host", "remote.invalid");
      return;
    }
    const host = req.headers.host ?? "";
    if (!/^(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$/.test(host)) return;
    out.setHeader("host", backend.host);
    if (req.headers.origin === `http://${host}`) out.setHeader("origin", backend.origin);
  };
  proxy.on("proxyReq", rewrite);
  proxy.on("proxyReqWs", rewrite);
};
const route: ProxyOptions = { target: backend.origin, configure: asLocal };

export default defineConfig(({ command }) => ({
  define: {
    // The dev page is never the backend's build; "dev" skips the version check.
    __HARNESS_WEB_COMMIT__: JSON.stringify(command === "serve" ? "dev" : commit),
    __HARNESS_WEB_VERSION__: JSON.stringify(version),
  },
  plugins: [
    solidPlugin(),
    // Precompress text assets; the server sends them as they are when the browser accepts gzip.
    {
      name: "harness-gzip",
      writeBundle(options, bundle) {
        for (const file of Object.keys(bundle)) {
          if (!/\.(js|css)$/.test(file)) continue;
          const path = join(options.dir!, file);
          writeFileSync(path + ".gz", gzipSync(readFileSync(path), { level: 9 }));
        }
      },
    },
    {
      name: "harness-build-marker",
      generateBundle() {
        this.emitFile({ type: "asset", fileName: "build-info.json", source: JSON.stringify({ web_commit: commit }) });
      },
      transformIndexHtml() {
        return [{ tag: "meta", attrs: { name: "harness-build", content: commit }, injectTo: "head" }];
      },
    },
  ],
  build: {
    target: "esnext",
    outDir: "dist",
    emptyOutDir: true,
  },
  server: {
    proxy: {
      "/rpc": { ...route, ws: true },
      "/auth": route,
      "/api": route,
      "/healthz": route,
    },
  },
}));
