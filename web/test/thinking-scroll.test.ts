import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { access, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { createServer } from "vite";
import solid from "vite-plugin-solid";

const root = fileURLToPath(new URL("../", import.meta.url));
const entry = "/test/replay/thinking-scroll.tsx";
const html = '<!doctype html><meta charset="utf-8"><div id="root"></div><script type="module" src="' + entry + '"></script>';

async function browserPath() {
  if (process.env.HARNESS_REPLAY_BROWSER) {
    await access(process.env.HARNESS_REPLAY_BROWSER);
    return process.env.HARNESS_REPLAY_BROWSER;
  }
  const paths = process.platform === "win32"
    ? [process.env["ProgramFiles(x86)"], process.env.ProgramFiles, process.env.LOCALAPPDATA].filter(Boolean).flatMap((dir) => [
      join(dir!, "Microsoft", "Edge", "Application", "msedge.exe"), join(dir!, "Google", "Chrome", "Application", "chrome.exe"),
    ])
    : ["/usr/bin/microsoft-edge", "/usr/bin/google-chrome", "/usr/bin/chromium", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"];
  for (const path of paths) if (await access(path).then(() => true, () => false)) return path;
}

async function until<T>(probe: () => Promise<T>, label: string): Promise<NonNullable<T>> {
  const deadline = Date.now() + 8000;
  do {
    const value = await probe();
    if (value) return value;
    await delay(50);
  } while (Date.now() < deadline);
  throw new Error("Timed out: " + label);
}

test("streamed thinking retains its open fold and scroll through replay and completion", { timeout: 35000 }, async (t) => {
  const exe = await browserPath();
  if (!exe) { t.skip("Edge/Chrome/Chromium not installed; set HARNESS_REPLAY_BROWSER to run"); return; }
  const profile = await mkdtemp(join(tmpdir(), "harness-thinking-regression-"));
  t.after(() => rm(profile, { recursive: true, force: true, maxRetries: 5 }));
  const server = await createServer({ root, configFile: false, plugins: [solid(), {
    name: "thinking-scroll-fixture",
    configureServer(vite) {
      vite.middlewares.use((req, res, next) => {
        if (req.url !== "/thinking-scroll") return next();
        res.setHeader("Content-Type", "text/html; charset=utf-8");
        res.end(html);
      });
    },
  }], server: { host: "127.0.0.1", port: 0, hmr: false, watch: null } });
  let ws: WebSocket | undefined;
  let child: ReturnType<typeof spawn> | undefined;
  let exited: Promise<unknown> | undefined;
  async function command(method: string, params = {}) {
    const id = ++commandId;
    const socket = ws!;
    return new Promise<any>((resolve, reject) => {
      const timer = setTimeout(() => { cleanup(); reject(new Error("DevTools timed out: " + method)); }, 7000);
      const cleanup = () => { clearTimeout(timer); socket.removeEventListener("message", response); socket.removeEventListener("close", closed); };
      const closed = () => { cleanup(); reject(new Error("DevTools closed: " + method)); };
      const response = ({ data }: MessageEvent) => {
        const message = JSON.parse(data);
        if (message.id !== id) return;
        cleanup();
        message.error ? reject(new Error(message.error.message)) : resolve(message.result);
      };
      socket.addEventListener("message", response);
      socket.addEventListener("close", closed);
      socket.send(JSON.stringify({ id, method, params }));
    });
  }
  let commandId = 0;
  try {
    await server.listen();
    const url = server.resolvedUrls!.local[0] + "thinking-scroll";
    child = spawn(exe, ["--headless=new", "--disable-extensions", "--disable-sync", "--disable-background-networking", "--disable-component-update", "--no-first-run", "--no-default-browser-check", "--remote-debugging-port=0", "--user-data-dir=" + profile, "about:blank"], { stdio: ["ignore", "ignore", "pipe"] });
    let stderr = "";
    child.stderr?.on("data", (chunk: Buffer) => { stderr = (stderr + chunk.toString()).slice(-1024); });
    let spawnError: Error | undefined;
    child.on("error", (error) => { spawnError = error; });
    exited = new Promise((resolve) => child!.once("close", resolve));
    const port = await until(async () => {
      if (spawnError) throw spawnError;
      if (child!.exitCode != null || child!.signalCode != null) {
        throw new Error("Browser exited before startup (" + (child!.signalCode ?? child!.exitCode) + "): " + stderr);
      }
      return (await readFile(join(profile, "DevToolsActivePort"), "utf8").catch(() => "")).split(/\r?\n/)[0];
    }, "browser debugging port");
    const targets = await fetch("http://127.0.0.1:" + port + "/json/list", { signal: AbortSignal.timeout(5000) }).then(r => r.json());
    const target = targets.find((p: { type: string; url: string }) => p.type === "page" && p.url === "about:blank");
    assert.ok(target?.webSocketDebuggerUrl, "isolated browser tab");
    const socket = ws = new WebSocket(target.webSocketDebuggerUrl);
    const connection = new Promise<void>((resolve, reject) => {
      socket.addEventListener("open", () => resolve(), { once: true });
      socket.addEventListener("error", () => reject(new Error("Cannot open DevTools WebSocket")), { once: true });
    });
    await Promise.race([connection, delay(6000, undefined, { ref: false }).then(() => { throw new Error("DevTools connection timed out"); })]);
    const navigation = await command("Page.navigate", { url });
    assert.equal(navigation.errorText, undefined);
    await command("Page.bringToFront");
    const evaluate = async (expression: string) => {
      const result = await command("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
      if (result.exceptionDetails) throw new Error(result.result.description ?? result.exceptionDetails.text);
      return result.result.value;
    };
    await until(() => evaluate("typeof window.replayThinkingScroll === 'function'").catch(() => false), "stream replay fixture");
    assert.deepEqual(await evaluate("window.replayTurnClocks()"), { turns: 21, running: 1, idle: 0 });
    const report = await evaluate("window.replayThinkingScroll()");
    t.diagnostic(JSON.stringify(report));
    assert.deepEqual(report.map((r: { step: string; marks: { open: boolean; top: number }[] }) => [r.step, ...r.marks.map(m => [m.open, m.top])]), [
      ["before handoff", [true, 430]], ["first durable part", [true, 430]], ["next request", [true, 430], [true, 275]],
      ["resync with earlier tool", [true, 430], [true, 275]], ["durable completion", [true, 430], [true, 275]],
      ["before legacy completion", [true, 430]], ["legacy completion", [true, 430]],
      ["before short handoff", [true, 430]], ["short durable prefix", [true, 430]], ["prefix caught up", [true, 430]],
    ]);
    assert.deepEqual(report[3].marks.map((m: { samePre: boolean; sameDetails: boolean }) => [m.samePre, m.sameDetails]), [[true, true], [true, true]]);
    assert.deepEqual(report[4].marks.map((m: { samePre: boolean; sameDetails: boolean }) => [m.samePre, m.sameDetails]), [[true, true], [true, true]]);
  } finally {
    if (ws?.readyState === WebSocket.OPEN) await command("Browser.close").catch(() => undefined);
    ws?.close();
    if (child && exited && !await Promise.race([exited.then(() => true), delay(2000, false, { ref: false })])) child.kill();
    await exited;
    await server.close();
  }
});
