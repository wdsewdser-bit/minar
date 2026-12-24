import { spawn } from "node:child_process";
import { once } from "node:events";
import { access, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import solid from "vite-plugin-solid";

const web = fileURLToPath(new URL("../../", import.meta.url));
const fixtureDir = join(web, "test", "fixtures", "replay");
const output = fileURLToPath(new URL("../../../review/ui-audit/replay/", import.meta.url));
const fixtures = (await readdir(fixtureDir))
  .filter((f) => f.endsWith(".json"))
  .sort()
  .map((f) => f.slice(0, -5));
const args = process.argv.slice(2);
const names = args.length === 1 && args[0] === "--all" ? fixtures : [...new Set(args)];
if (!names.length || names.some((name) => !fixtures.includes(name) || !/^[a-z0-9][a-z0-9-]*$/.test(name))) {
  console.error("Usage: node web/test/replay/capture.mjs --all | <fixture> [<fixture> ...]");
  console.error("Fixtures:", fixtures.join(", "));
  process.exit(2);
}

async function chromium() {
  const override = process.env.HARNESS_REPLAY_BROWSER;
  if (override) {
    await access(override);
    return override;
  }
  // Same system Edge / Chrome already used by the repository's browser tool.
  const paths =
    process.platform === "win32"
      ? [process.env["ProgramFiles(x86)"], process.env.ProgramFiles, process.env.LOCALAPPDATA]
          .filter(Boolean)
          .flatMap((dir) => [
            join(dir, "Microsoft", "Edge", "Application", "msedge.exe"),
            join(dir, "Google", "Chrome", "Application", "chrome.exe"),
          ])
      : [
          "/usr/bin/microsoft-edge",
          "/usr/bin/google-chrome",
          "/usr/bin/chromium",
          "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
          "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ];
  for (const path of paths) {
    try {
      await access(path);
      return path;
    } catch {
      /* try next system install */
    }
  }
  throw new Error("No installed Edge/Chrome/Chromium found; set HARNESS_REPLAY_BROWSER to its executable");
}

async function until(label, probe) {
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    const value = await probe();
    if (value) return value;
    await delay(100);
  }
  throw new Error("Timed out waiting for " + label);
}

async function connect(url) {
  const ws = new WebSocket(url);
  let id = 0;
  const pending = new Map();
  ws.addEventListener("message", ({ data }) => {
    const msg = JSON.parse(data);
    const call = pending.get(msg.id);
    if (!call) return;
    pending.delete(msg.id);
    clearTimeout(call.timer);
    if (msg.error) call.reject(new Error(msg.error.message));
    else call.resolve(msg.result);
  });
  const opened = new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", () => reject(new Error("Could not open browser DevTools WebSocket")), { once: true });
  });
  const timeout = setTimeout(() => ws.close(), 6000);
  try {
    await opened;
  } finally {
    clearTimeout(timeout);
  }
  ws.addEventListener("close", () => {
    for (const call of pending.values()) {
      clearTimeout(call.timer);
      call.reject(new Error("DevTools WebSocket closed"));
    }
    pending.clear();
  });
  return {
    close: () => ws.close(),
    send(method, params = {}) {
      return new Promise((resolve, reject) => {
        if (ws.readyState !== WebSocket.OPEN) {
          reject(new Error("DevTools WebSocket not open"));
          return;
        }
        const current = ++id;
        const timer = setTimeout(() => {
          pending.delete(current);
          reject(new Error("Timed out: " + method));
        }, 8000);
        pending.set(current, { resolve, reject, timer });
        ws.send(JSON.stringify({ id: current, method, params }));
      });
    },
  };
}

// For screenshots only: stand-in for attachment bytes deliberately not exported from production.
const placeholder =
  '<svg xmlns="http://www.w3.org/2000/svg" width="160" height="72" viewBox="0 0 160 72"><rect width="160" height="72" fill="#252630"/><text x="80" y="40" fill="#a7a9c1" text-anchor="middle" font-family="sans-serif" font-size="12">Offline replay</text></svg>';
const offlineAttachments = {
  name: "replay-offline-attachments",
  configureServer(server) {
    server.middlewares.use((req, res, next) => {
      if (!/^\/api\/sessions\/[^/?]+\/attachments\/[^/?]+$/.test(req.url ?? "")) return next();
      res.setHeader("Content-Type", "image/svg+xml");
      res.end(placeholder);
    });
  },
};

const focus = {
  attachments: [".message-attachments"],
  "bash-failure": [".tool-card.is-failed"],
  "prefetch-local": [".prefetch-card"],
  "prefetch-subagent": [".subagent-card", ".prefetch-card"],
  "read-rpc": [".flow-tool .tool-card", ".prefetch-card"],
};

const executable = await chromium();
const profile = await mkdtemp(join(tmpdir(), "harness-replay-"));
let server, child, exited, cdp;
try {
  server = await createServer({
    root: web,
    configFile: false,
    plugins: [solid(), offlineAttachments],
    server: {
      host: "127.0.0.1",
      port: 0,
      hmr: false,
      watch: null,
      headers: {
        "Content-Security-Policy":
          "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'",
      },
    },
  });
  await server.listen();
  const address = server.httpServer.address();
  if (typeof address !== "object" || !address || address.port === 8787) throw new Error("Invalid preview listener");
  const base = "http://127.0.0.1:" + address.port;
  child = spawn(
    executable,
    [
      "--headless=new",
      "--disable-background-networking",
      "--no-first-run",
      "--no-default-browser-check",
      "--remote-debugging-address=127.0.0.1",
      "--remote-debugging-port=0",
      "--user-data-dir=" + profile,
      "about:blank",
    ],
    { stdio: "ignore" },
  );
  let spawnError;
  child.on("error", (err) => {
    spawnError = err;
  });
  exited = once(child, "close").catch(() => undefined);
  const port = await until("DevToolsActivePort", async () => {
    if (spawnError) throw spawnError;
    if (child.exitCode !== null) throw new Error("Browser exited early: " + child.exitCode);
    const contents = await readFile(join(profile, "DevToolsActivePort"), "utf8").catch((err) => {
      if (err.code !== "ENOENT") throw err;
      return "";
    });
    const first = contents.split(/\r?\n/)[0];
    return /^\d+$/.test(first) ? Number(first) : 0;
  });
  const targets = await fetch("http://127.0.0.1:" + port + "/json/list", { signal: AbortSignal.timeout(5000) }).then(
    (res) => res.json(),
  );
  const target = targets.find((t) => t.type === "page" && t.url === "about:blank");
  if (!target?.webSocketDebuggerUrl) throw new Error("Browser did not create an isolated page");
  cdp = await connect(target.webSocketDebuggerUrl);
  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await cdp.send("Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (exceptionDetails) throw new Error(result?.description ?? exceptionDetails.text);
    return result.value;
  };
  for (const name of names) {
    const dir = join(output, name);
    await mkdir(dir, { recursive: true });
    for (const [width, height] of [
      [1440, 900],
      [375, 812],
    ]) {
      const mobile = width < 768;
      await cdp.send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
      await cdp.send("Emulation.setTouchEmulationEnabled", { enabled: mobile });
      const url = base + "/test/replay/index.html?fixture=" + name + "&viewport=" + width;
      const navigation = await cdp.send("Page.navigate", { url });
      if (navigation.errorText) throw new Error(navigation.errorText);
      await until("rendered " + name, async () => {
        const status = await evaluate(
          "location.href === " +
            JSON.stringify(url) +
            " && document.body && [document.body.dataset.replayReady, document.body.dataset.replayError]",
        ).catch((err) => {
          if (!/context|navigat/i.test(err.message)) throw err;
          return null;
        });
        if (status?.[1]) throw new Error(status[1]);
        return status?.[0];
      });
      const frame = await evaluate(
        "(async () => { " +
          "const nodes = " +
          JSON.stringify(focus[name] ?? [".tool-card", ".msg-user"]) +
          ".map(s => document.querySelector(s));" +
          'if (!nodes[0]) throw new Error("Screenshot focus not rendered");' +
          'for (const node of nodes) if (node?.matches("details")) node.open = true;' +
          'await document.fonts.ready; await Promise.all([...document.images].map(img => { img.loading = "eager"; return img.decode().catch(() => {}); }));' +
          'nodes[0].scrollIntoView({block: "start"}); await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));' +
          "return [innerWidth, innerHeight]; })()",
      );
      if (frame[0] !== width || frame[1] !== height) throw new Error("Unexpected viewport: " + frame.join("x"));
      const { data } = await cdp.send("Page.captureScreenshot", {
        format: "png",
        captureBeyondViewport: false,
        fromSurface: true,
      });
      const image = Buffer.from(data, "base64");
      if (image.readUInt32BE(16) !== width || image.readUInt32BE(20) !== height)
        throw new Error("Unexpected PNG dimensions");
      await writeFile(join(dir, width + "x" + height + ".png"), image);
      console.log(name + "/" + width + "x" + height + ".png");
    }
  }
} finally {
  if (cdp) {
    await cdp.send("Browser.close").catch(() => {});
    cdp.close();
  }
  if (child) {
    if (!(await Promise.race([exited.then(() => true), delay(2500, false, { ref: false })]))) child.kill();
    await exited;
  }
  await server?.close();
  await rm(profile, { recursive: true, force: true, maxRetries: 5 });
}
