import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { access, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { TestContext } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import solid from "vite-plugin-solid";
import { createServer } from "./viteServer.ts";

const root = fileURLToPath(new URL("../", import.meta.url));
const FIXTURE = "browser-fixture";
/** Only a browser that hangs may run into this: a busy machine needs seconds for a single step. */
const STEP_MS = 30_000;
const fixturePage = (entry: string) =>
  `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0, viewport-fit=cover"><div id="root"></div><script type="module" src="${entry}"></script>`;

async function browserPath() {
  if (process.env.HARNESS_REPLAY_BROWSER) {
    await access(process.env.HARNESS_REPLAY_BROWSER);
    return process.env.HARNESS_REPLAY_BROWSER;
  }
  const paths =
    process.platform === "win32"
      ? [process.env["ProgramFiles(x86)"], process.env.ProgramFiles, process.env.LOCALAPPDATA]
          .filter(Boolean)
          .flatMap((dir) => [
            join(dir!, "Microsoft", "Edge", "Application", "msedge.exe"),
            join(dir!, "Google", "Chrome", "Application", "chrome.exe"),
          ])
      : [
          "/usr/bin/microsoft-edge",
          "/usr/bin/google-chrome",
          "/usr/bin/chromium",
          "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ];
  for (const path of paths)
    if (
      await access(path).then(
        () => true,
        () => false,
      )
    )
      return path;
}

export async function until<T>(probe: () => Promise<T>, label: string, timeoutMs = STEP_MS): Promise<NonNullable<T>> {
  const deadline = Date.now() + timeoutMs;
  do {
    const value = await probe();
    if (value) return value;
    await delay(50);
  } while (Date.now() < deadline);
  throw new Error("Timed out: " + label);
}

const VIRTUAL_KEYS = {
  Backspace: 8,
  Tab: 9,
  Enter: 13,
  Escape: 27,
  End: 35,
  Home: 36,
  ArrowLeft: 37,
  ArrowUp: 38,
  ArrowRight: 39,
  ArrowDown: 40,
};

/** Key events that go through the browser's own text editing, unlike a scripted `input.value = …`. */
export interface Keyboard {
  type(text: string): Promise<void>;
  press(key: keyof typeof VIRTUAL_KEYS, options?: { shift?: boolean }): Promise<void>;
}

export interface Tab {
  /** Loads the page again, with nothing left from before. */
  reload(): Promise<void>;
  /** Sizes the page. Below 500 px it also behaves like a phone. */
  resize(width: number, height: number): Promise<void>;
  /** A PNG of what the page shows now. */
  screenshot(): Promise<Buffer>;
}

/** Runs `run` in an isolated headless browser. `source` is a page of the web root, or a .tsx module that gets a bare page with #root. */
export async function inBrowser(
  t: Pick<TestContext, "after" | "skip">,
  source: string,
  run: (evaluate: (expression: string) => Promise<any>, keyboard: Keyboard, tab: Tab) => Promise<void>,
) {
  const exe = await browserPath();
  if (!exe) {
    t.skip("Edge/Chrome/Chromium not installed; set HARNESS_REPLAY_BROWSER to run");
    return;
  }
  const profile = await mkdtemp(join(tmpdir(), "harness-web-browser-"));
  // The last processes of the browser can hold their lock files for some seconds after it closed.
  t.after(() => rm(profile, { recursive: true, force: true, maxRetries: 15, retryDelay: 100 }));
  const server = await createServer({
    root,
    configFile: false,
    define: { __HARNESS_WEB_COMMIT__: '"dev"' },
    plugins: [
      solid(),
      {
        name: "browser-fixture",
        configureServer(vite) {
          vite.middlewares.use((req, res, next) => {
            if (req.url?.split("?")[0] !== "/" + FIXTURE) return next();
            res.setHeader("Content-Type", "text/html; charset=utf-8");
            res.end(fixturePage("/" + source));
          });
        },
      },
    ],
    server: { host: "127.0.0.1", port: 0, hmr: false, watch: null },
  });
  let ws: WebSocket | undefined;
  let child: ReturnType<typeof spawn> | undefined;
  let exited: Promise<unknown> | undefined;
  async function command(method: string, params = {}) {
    const id = ++commandId;
    const socket = ws!;
    return new Promise<any>((resolve, reject) => {
      const timer = setTimeout(() => {
        cleanup();
        reject(new Error("DevTools timed out: " + method));
      }, STEP_MS);
      const cleanup = () => {
        clearTimeout(timer);
        socket.removeEventListener("message", response);
        socket.removeEventListener("close", closed);
      };
      const closed = () => {
        cleanup();
        reject(new Error("DevTools closed: " + method));
      };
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
    const url = server.resolvedUrls!.local[0] + (source.endsWith(".tsx") ? FIXTURE : source);
    child = spawn(
      exe,
      [
        "--headless=new",
        "--disable-extensions",
        "--disable-sync",
        "--disable-background-networking",
        "--disable-component-update",
        "--no-first-run",
        "--no-default-browser-check",
        "--remote-debugging-port=0",
        "--user-data-dir=" + profile,
        "about:blank",
      ],
      { stdio: ["ignore", "ignore", "pipe"] },
    );
    let stderr = "";
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr = (stderr + chunk.toString()).slice(-1024);
    });
    let spawnError: Error | undefined;
    child.on("error", (error) => {
      spawnError = error;
    });
    exited = new Promise((resolve) => child!.once("close", resolve));
    const port = await until(async () => {
      if (spawnError) throw spawnError;
      if (child!.exitCode != null || child!.signalCode != null) {
        throw new Error("Browser exited before startup (" + (child!.signalCode ?? child!.exitCode) + "): " + stderr);
      }
      return (await readFile(join(profile, "DevToolsActivePort"), "utf8").catch(() => "")).split(/\r?\n/)[0];
    }, "browser debugging port");
    const targets = await fetch("http://127.0.0.1:" + port + "/json/list", {
      signal: AbortSignal.timeout(STEP_MS),
    }).then((r) => r.json());
    const target = targets.find((p: { type: string; url: string }) => p.type === "page" && p.url === "about:blank");
    assert.ok(target?.webSocketDebuggerUrl, "isolated browser tab");
    const socket = (ws = new WebSocket(target.webSocketDebuggerUrl));
    const connection = new Promise<void>((resolve, reject) => {
      socket.addEventListener("open", () => resolve(), { once: true });
      socket.addEventListener("error", () => reject(new Error("Cannot open DevTools WebSocket")), { once: true });
    });
    await Promise.race([
      connection,
      delay(STEP_MS, undefined, { ref: false }).then(() => {
        throw new Error("DevTools connection timed out");
      }),
    ]);
    await command("Page.bringToFront");
    const evaluate = async (expression: string) => {
      const result = await command("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
      if (result.exceptionDetails) throw new Error(result.result.description ?? result.exceptionDetails.text);
      return result.result.value;
    };
    const key = async (event: object) => {
      await command("Input.dispatchKeyEvent", { type: "keyDown", ...event });
      await command("Input.dispatchKeyEvent", { type: "keyUp", ...event, text: undefined });
    };
    let visit = 0;
    const load = async () => {
      // A new profile is empty, and its first access to the storage can take a minute while seven browsers start.
      if (visit) await command("Storage.clearDataForOrigin", { origin: new URL(url).origin, storageTypes: "all" });
      const navigation = await command("Page.navigate", { url: `${url}?visit=${++visit}` });
      assert.equal(navigation.errorText, undefined);
      // The first page load compiles the fixture and all its imports, which takes long when other test files run too.
      await until(
        () =>
          evaluate(`location.search === "?visit=${visit}" && document.readyState === "complete"`).catch(() => false),
        "page load",
        40_000,
      );
    };
    await load();
    const keyboard: Keyboard = {
      type: async (text) => {
        for (const char of text) await key({ key: char, text: char });
      },
      press: (name, { shift = false } = {}) =>
        key({
          key: name,
          code: name,
          windowsVirtualKeyCode: VIRTUAL_KEYS[name],
          modifiers: shift ? 8 : 0,
          ...(name === "Enter" ? { text: "\r" } : {}),
        }),
    };
    const tab: Tab = {
      reload: load,
      resize: async (width, height) => {
        const mobile = width < 500;
        await command("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
        await command("Emulation.setTouchEmulationEnabled", { enabled: mobile });
      },
      screenshot: async () => Buffer.from((await command("Page.captureScreenshot", { format: "png" })).data, "base64"),
    };
    await run(evaluate, keyboard, tab);
  } finally {
    if (ws?.readyState === WebSocket.OPEN) await command("Browser.close").catch(() => undefined);
    try {
      ws?.close();
    } catch {
      /* ignore */
    }
    if (child && exited) {
      const closedCleanly = await Promise.race([exited.then(() => true), delay(1500, false, { ref: false })]);
      if (!closedCleanly) {
        if (process.platform === "win32" && child.pid) {
          try {
            execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", timeout: 3000 });
          } catch {
            /* already exited */
          }
        }
        try {
          child.kill("SIGKILL");
        } catch {
          /* ignore */
        }
        await Promise.race([exited.then(() => true), delay(2500, false, { ref: false })]);
      }
      child.stderr?.destroy();
    }
    const httpSrv = server.httpServer as { closeAllConnections?: () => void } | null;
    httpSrv?.closeAllConnections?.();
    await Promise.race([server.close(), delay(3000, undefined, { ref: false })]);
  }
}
