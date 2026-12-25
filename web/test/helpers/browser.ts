import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { access, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, type TestContext } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import solid from "vite-plugin-solid";
import { createServer } from "./viteServer.ts";

const root = fileURLToPath(new URL("../../", import.meta.url));
const FIXTURE = "browser-fixture";
/** Only a browser that hangs may run into this: a busy machine needs seconds for a single step. */
const STEP_MS = 60_000;
/** The same for a whole scenario of many steps. */
export const SCENARIO_MS = 300_000;

/** Stands in for every attachment, because no session has stored any here. */
const PICTURE =
  '<svg xmlns="http://www.w3.org/2000/svg" width="160" height="72"><rect width="160" height="72" fill="#7aa2c8"/></svg>';
/** The module may still wait for its texts when the page has loaded, so it says itself when it is done. */
const fixturePage = (entry: string) =>
  `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0, viewport-fit=cover"><div id="root"></div><script type="module">import "${entry}"; window.moduleDone = true;</script>`;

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
  /** Moves the mouse without a button pressed. */
  hover(to: [x: number, y: number]): Promise<void>;
  /** Presses the mouse at one point and releases it at another. The same point twice is a click. */
  drag(from: [x: number, y: number], to: [x: number, y: number]): Promise<void>;
  /** A PNG of what the page shows now. */
  screenshot(): Promise<Buffer>;
}

/** Serves the web root, and a bare page with #root for the module that the address names as its entry. */
async function startServer() {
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
            const { pathname, searchParams } = new URL(req.url!, "http://localhost");
            if (/^\/api\/sessions\/[^/]+\/attachments\//.test(pathname)) {
              res.setHeader("Content-Type", "image/svg+xml");
              return res.end(PICTURE);
            }
            if (pathname !== "/" + FIXTURE) return next();
            res.setHeader("Content-Type", "text/html; charset=utf-8");
            res.end(fixturePage("/" + searchParams.get("entry")));
          });
        },
      },
    ],
    server: { host: "127.0.0.1", hmr: false, watch: null },
  });
  await server.listen();
  return {
    origin: server.resolvedUrls!.local[0],
    close: async () => {
      (server.httpServer as { closeAllConnections?: () => void } | null)?.closeAllConnections?.();
      await Promise.race([server.close(), delay(3000, undefined, { ref: false })]);
    },
  };
}

type Answer = { result?: any; error?: { message: string } };

/** Starts a headless browser with an empty profile and connects to it. */
async function startBrowser(exe: string) {
  const profile = await mkdtemp(join(tmpdir(), "harness-web-browser-"));
  const child = spawn(
    exe,
    [
      "--headless=new",
      // A mouse, also on a machine that has none: there the page would show what a touch screen shows.
      "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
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
  const exited = new Promise<true>((resolve) => child.once("close", () => resolve(true)));
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => {
    stderr = (stderr + chunk.toString()).slice(-1024);
  });
  let spawnError: Error | undefined;
  child.on("error", (error) => {
    spawnError = error;
  });

  let ws: WebSocket | undefined;
  const waiting = new Map<number, (answer: Answer) => void>();
  let lastId = 0;
  /** Sends a DevTools command to the page of `sessionId`, or to the browser itself. */
  const command = (method: string, params = {}, sessionId?: string) =>
    new Promise<any>((resolve, reject) => {
      const id = ++lastId;
      const timer = setTimeout(() => settle({ error: { message: "timed out" } }), STEP_MS);
      const settle = ({ result, error }: Answer) => {
        clearTimeout(timer);
        waiting.delete(id);
        error ? reject(new Error(`DevTools ${method}: ${error.message}`)) : resolve(result);
      };
      if (ws?.readyState !== WebSocket.OPEN) return settle({ error: { message: "the browser is closed" } });
      waiting.set(id, settle);
      ws.send(JSON.stringify({ id, method, params, sessionId }));
    });

  const close = async () => {
    await command("Browser.close").catch(() => undefined);
    ws?.close();
    if (!(await Promise.race([exited, delay(3000, false, { ref: false })]))) {
      if (process.platform === "win32" && child.pid) {
        try {
          execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", timeout: STEP_MS });
        } catch {
          /* already exited */
        }
      }
      child.kill("SIGKILL");
      await Promise.race([exited, delay(3000, false, { ref: false })]);
    }
    child.stderr.destroy();
    // The last processes of the browser can hold their lock files for some seconds after it closed.
    await rm(profile, { recursive: true, force: true, maxRetries: 15, retryDelay: 100 });
  };

  try {
    const port = await until(async () => {
      if (spawnError) throw spawnError;
      if (child.exitCode != null || child.signalCode != null)
        throw new Error("Browser exited before startup (" + (child.signalCode ?? child.exitCode) + "): " + stderr);
      return (await readFile(join(profile, "DevToolsActivePort"), "utf8").catch(() => "")).split(/\r?\n/)[0];
    }, "browser debugging port");
    const version = await fetch(`http://127.0.0.1:${port}/json/version`, { signal: AbortSignal.timeout(STEP_MS) });
    const socket = new WebSocket((await version.json()).webSocketDebuggerUrl);
    ws = socket;
    socket.addEventListener("message", ({ data }) => {
      const message = JSON.parse(data);
      waiting.get(message.id)?.(message);
      // A page with unsent text asks before it is left. Nobody else would answer, and the next page would never load.
      if (message.method === "Page.javascriptDialogOpening" && message.params.type === "beforeunload")
        command("Page.handleJavaScriptDialog", { accept: true }, message.sessionId).catch(() => undefined);
    });
    socket.addEventListener("close", () => {
      for (const settle of waiting.values()) settle({ error: { message: "the browser closed" } });
    });
    await until(async () => {
      if (socket.readyState > WebSocket.OPEN) throw new Error("Cannot open the DevTools connection");
      return socket.readyState === WebSocket.OPEN;
    }, "the DevTools connection");
  } catch (error) {
    await close();
    throw error;
  }
  return { command, close };
}

const closing: (() => Promise<void>)[] = [];
async function startStage(exe: string) {
  const browser = startBrowser(exe);
  const server = startServer();
  for (const part of [browser, server]) closing.push(() => part.then(({ close }) => close()).catch(() => undefined));
  return { command: (await browser).command, origin: (await server).origin };
}

/** The browser and the server of this process: every scenario uses them, and the first one starts them. */
let stage: ReturnType<typeof startStage> | undefined;

/** Ends what the scenarios shared. Tests need no call of their own. */
export async function closeBrowser() {
  stage = undefined;
  await Promise.all(closing.splice(0).map((close) => close()));
}
after(closeBrowser);

/** Runs `run` in a new window without any stored data. `source` is a page of the web root, or a .tsx module that gets a bare page with #root. */
export async function inBrowser(
  t: Pick<TestContext, "skip">,
  source: string,
  run: (evaluate: (expression: string) => Promise<any>, keyboard: Keyboard, tab: Tab) => Promise<void>,
) {
  const exe = await browserPath();
  if (!exe) {
    t.skip("Edge/Chrome/Chromium not installed; set HARNESS_REPLAY_BROWSER to run");
    return;
  }
  stage ??= startStage(exe);
  const { command, origin } = await stage;
  const { browserContextId } = await command("Target.createBrowserContext");
  try {
    let targetId: string | undefined;
    let sessionId: string;
    const page = (method: string, params = {}) => command(method, params, sessionId);
    const evaluate = async (expression: string) => {
      const result = await page("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
      if (result.exceptionDetails) throw new Error(result.result.description ?? result.exceptionDetails.text);
      return result.result.value;
    };
    const key = async (event: object) => {
      await page("Input.dispatchKeyEvent", { type: "keyDown", ...event });
      await page("Input.dispatchKeyEvent", { type: "keyUp", ...event, text: undefined });
    };
    const fixture = source.endsWith(".tsx");
    const url = new URL(fixture ? `${FIXTURE}?entry=${source}` : source, origin);
    const loaded = `location.origin === "${url.origin}" && document.readyState === "complete"${fixture ? " && window.moduleDone" : ""}`;
    let size: [width: number, height: number] | undefined;
    const resize = async (width: number, height: number) => {
      size = [width, height];
      const mobile = width < 500;
      await page("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile });
      await page("Emulation.setTouchEmulationEnabled", { enabled: mobile });
    };
    // Every visit gets a tab of its own: a step back that the last page still has to do would take the new page away.
    const load = async () => {
      const last = targetId;
      ({ targetId } = await command("Target.createTarget", { url: "about:blank", browserContextId }));
      ({ sessionId } = await command("Target.attachToTarget", { targetId, flatten: true }));
      await page("Page.enable");
      await page("Page.bringToFront");
      if (size) await resize(...size);
      if (last) {
        await command("Target.closeTarget", { targetId: last });
        await page("Storage.clearDataForOrigin", { origin: url.origin, storageTypes: "all" });
      }
      const navigation = await page("Page.navigate", { url: url.href });
      assert.equal(navigation.errorText, undefined);
      // The first visit compiles the module and all its imports.
      await until(() => evaluate(loaded).catch(() => false), "page load");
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
      resize,
      hover: ([x, y]) => page("Input.dispatchMouseEvent", { type: "mouseMoved", x, y }),
      drag: async (from, to) => {
        const mouse = (type: string, [x, y]: [number, number], buttons: number) =>
          page("Input.dispatchMouseEvent", { type, x, y, button: "left", buttons, clickCount: 1 });
        await mouse("mousePressed", from, 1);
        await mouse("mouseMoved", to, 1);
        await mouse("mouseReleased", to, 0);
      },
      screenshot: async () => Buffer.from((await page("Page.captureScreenshot", { format: "png" })).data, "base64"),
    };
    await run(evaluate, keyboard, tab);
  } finally {
    await command("Target.disposeBrowserContext", { browserContextId }).catch(() => undefined);
  }
}

/** The real App in a page of its own, on a server that a scenario prepares (replay/fakeBackend.ts). */
export interface AppPage {
  evaluate(expression: string): Promise<any>;
  keyboard: Keyboard;
  tab: Tab;
  /** Waits until `expression` is true in the page. */
  seen(expression: string, label: string): Promise<any>;
  /** Runs `prepare` in an empty page, starts the App and waits for its first subscription, or for `ready`. */
  start(prepare: string, ready?: string): Promise<void>;
}

export function inApp(t: Pick<TestContext, "skip">, run: (app: AppPage) => Promise<void>) {
  return inBrowser(t, "test/replay/app.tsx", (evaluate, keyboard, tab) => {
    const seen = (expression: string, label: string) => until(() => evaluate(expression), label);
    const start = async (
      prepare: string,
      ready = "backend.calls.some((call) => call.method === 'event.subscribe')",
    ) => {
      await tab.reload();
      await evaluate(`${prepare}; void startApp()`);
      await seen(ready, "the App starts");
    };
    return run({ evaluate, keyboard, tab, seen, start });
  });
}
