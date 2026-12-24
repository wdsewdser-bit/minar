// Opt-in local companion. The official Codex app-server owns all authentication
// and Persistent execution; Minar never constructs subscription model requests.
import { spawn } from "node:child_process";
import { mkdtemp, realpath, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { extname, isAbsolute, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const MODEL = "gpt-6.3-astra";
const EFFORT = "persistent";
const TRANSPORT = "codex-app-server";
const CONTROL_MS = 15_000;
const MAX_FRAME = 2 * 1024 * 1024;
const MAX_QUEUED = 256;
const idOk = (id) => typeof id === "string" && /^[a-zA-Z0-9_-]{1,128}$/.test(id);
const chatgptAuth = (auth) => auth === "chatgpt" || auth === "chatgptAuthTokens";
const unavailable = (message) => new Error(message);
const readOnly = { type: "readOnly", networkAccess: false };
const standardTier = (tier) => tier === null || tier === "default";

/**
 * @typedef {{ type:'capability', model:'gpt-6.3-astra', effort:'persistent', transport:'codex-app-server', auth:'chatgpt' }
 * | { type:'thread', threadId:string }
 * | { type:'started', threadId:string, turnId:string }
 * | { type:'text_delta', threadId:string, turnId:string, itemId:string, text:string }
 * | { type:'finished', threadId:string, turnId:string|null, status:'completed'|'interrupted'|'failed'|'unknown', reason?:string }} CompanionEvent
 */

class AppServerWire {
  #queue = [];
  #pending;
  #ended;
  #line = "";
  #id = 0;

  constructor(child, controlMs) {
    this.child = child;
    this.controlMs = controlMs;
    this.closed = new Promise((done) => child.once("close", done));
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      if (this.#ended) return;
      try {
        const lines = (this.#line + chunk).split("\n");
        this.#line = lines.pop();
        if (this.#line.length > MAX_FRAME) throw unavailable("Oversized companion frame");
        for (const line of lines) {
          if (line.length > MAX_FRAME) throw unavailable("Oversized companion frame");
          if (line.trim()) this.#push(JSON.parse(line));
        }
      } catch {
        this.#finish(unavailable("Invalid or oversized Codex app-server output"));
      }
    });
    child.stdout.on("end", () => this.#finish(unavailable("Codex app-server disconnected")));
    child.stdout.on("error", () => this.#finish(unavailable("Cannot read Codex app-server output")));
    child.stdin.on("error", () => this.#finish(unavailable("Cannot write to Codex app-server")));
    child.on("error", () => this.#finish(unavailable("Cannot start configured Codex app-server")));
  }

  #push(frame) {
    if (!frame || typeof frame !== "object" || Array.isArray(frame)) throw unavailable("Invalid companion frame");
    // All server-initiated requests, including writes, approvals, and
    // credential refresh requests, are rejected. Never send secrets or grants.
    if (typeof frame.method === "string" && frame.id !== undefined) {
      this.send({ id: frame.id, error: { code: -32601, message: "This companion does not grant server requests" } });
      return;
    }
    if (this.#pending) {
      this.#pending.resolve(frame);
    } else {
      if (this.#queue.length >= MAX_QUEUED) throw unavailable("Companion event queue full");
      this.#queue.push(frame);
    }
  }

  #finish(error) {
    this.#ended ??= error;
    this.#pending?.reject(this.#ended);
  }

  send(body) {
    if (this.#ended) throw this.#ended;
    this.child.stdin.write(JSON.stringify(body) + "\n");
  }

  next(signal) {
    if (signal?.aborted) return Promise.reject(signal.reason);
    if (this.#queue.length) return Promise.resolve(this.#queue.shift());
    if (this.#ended) return Promise.reject(this.#ended);
    return new Promise((resolve, reject) => {
      const onAbort = () => this.#pending?.reject(signal.reason);
      const finish = (fn, value) => {
        this.#pending = undefined;
        signal?.removeEventListener("abort", onAbort);
        fn(value);
      };
      this.#pending = {
        resolve: (value) => finish(resolve, value),
        reject: (error) => finish(reject, error),
      };
      signal?.addEventListener("abort", onAbort, { once: true });
    });
  }

  async call(method, params, { signal, observe } = {}) {
    const id = ++this.#id;
    const deadline = AbortSignal.timeout(this.controlMs);
    const stop = signal ? AbortSignal.any([signal, deadline]) : deadline;
    stop.throwIfAborted();
    this.send({ id, method, params });
    for (;;) {
      const frame = await this.next(stop);
      if (frame.id === id) {
        if (frame.error || !frame.result || typeof frame.result !== "object") {
          throw unavailable("Codex app-server rejected " + method);
        }
        return frame.result;
      }
      if (frame.method) observe?.(frame);
      else throw unavailable("Unexpected Codex app-server response ID");
    }
  }

  async close() {
    this.child.stdin.end();
    if (await Promise.race([this.closed.then(() => true), delay(2000, false, { ref: false })])) return;
    this.child.kill();
    await Promise.race([this.closed, delay(1000, undefined, { ref: false })]);
  }
}

async function localProfile(options) {
  if (
    typeof options.binary !== "string" ||
    typeof options.home !== "string" ||
    !isAbsolute(options.binary) ||
    !isAbsolute(options.home)
  ) {
    throw unavailable("Supply absolute paths to the official Codex executable and a dedicated Codex home");
  }
  const binary = await realpath(options.binary).catch(() => undefined);
  if (
    !binary ||
    !(await stat(binary)).isFile() ||
    (process.platform === "win32" && extname(binary).toLowerCase() !== ".exe")
  ) {
    throw unavailable("The configured Codex executable is not a regular executable file");
  }
  const home = await realpath(options.home).catch(() => undefined);
  if (!home || !(await stat(home)).isDirectory()) throw unavailable("The dedicated Codex home must already exist");
  const config = await stat(join(home, "config.toml")).catch((error) => {
    if (error.code !== "ENOENT") throw unavailable("Cannot verify the companion profile has no custom configuration");
  });
  if (config && (!config.isFile() || config.size > 0)) {
    throw unavailable("Use a dedicated Codex home without a custom config.toml; this companion is prompt-only");
  }
  return { binary, home };
}

function launchAppServer({ binary, home }, cwd, spawnChild) {
  // Do not forward API keys, custom endpoints, Minar credentials, or proxies.
  // The official process can only use its explicitly selected local profile.
  const env = { CODEX_HOME: home };
  for (const key of ["PATH", "HOME", "USERPROFILE", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"]) {
    const actualKey = Object.keys(process.env).find((candidate) => candidate.toLowerCase() === key.toLowerCase());
    if (actualKey) env[key] = process.env[actualKey];
  }
  const config = ["hooks", "plugin_hooks", "apps", "plugins", "multi_agent", "multi_agent_v2"].flatMap((feature) => [
    "-c",
    "features." + feature + "=false",
  ]);
  return spawnChild(binary, [...config, "-c", 'web_search="disabled"', "app-server", "--listen", "stdio://"], {
    cwd,
    env,
    windowsHide: true,
    shell: false,
    stdio: ["pipe", "pipe", "ignore"],
  });
}

async function assertSubscription(wire, options) {
  const result = await wire.call("account/read", { refreshToken: false }, options);
  if (result.account?.type !== "chatgpt" || result.requiresOpenaiAuth !== true) {
    throw unavailable("The configured companion must already be signed into ChatGPT; no API-key fallback");
  }
}

async function verifyCapability(wire, signal) {
  const options = { signal };
  await wire.call(
    "initialize",
    {
      clientInfo: { name: "minar", title: "Minar", version: "1" },
      capabilities: { experimentalApi: true, requestAttestation: false },
    },
    options,
  );
  wire.send({ method: "initialized" });
  // Use the documented redacted provider listing, not config/read or auth
  // files. A configured override/custom gateway must not receive a prompt.
  const providers = await wire.call("modelProvider/list", {}, options);
  const openai = Array.isArray(providers.data) && providers.data.find((v) => v.id === "openai");
  if (providers.defaultProviderId !== "openai" || openai?.settings?.type !== "openai" || openai.baseUrl !== null) {
    throw unavailable("The companion must use the built-in OpenAI provider with no custom endpoint");
  }
  await assertSubscription(wire, options);
  const cursors = new Set();
  let cursor;
  do {
    const page = await wire.call(
      "model/list",
      { modelProvider: "openai", includeHidden: false, limit: 50, cursor },
      options,
    );
    if (!Array.isArray(page.data)) throw unavailable("Invalid companion model catalog");
    if (
      page.data.some(
        (model) =>
          model.model === MODEL &&
          model.hidden === false &&
          Array.isArray(model.supportedReasoningEfforts) &&
          model.supportedReasoningEfforts.some((option) => option.reasoningEffort === EFFORT),
      )
    )
      return;
    cursor = page.nextCursor;
    if (!cursor) break;
    if (typeof cursor !== "string" || cursor.length > 1024 || cursors.has(cursor) || cursors.size >= 10) break;
    cursors.add(cursor);
  } while (cursor);
  throw unavailable("This companion does not currently advertise GPT-6.3 Astra Persistent; no fallback");
}

function validateThread(result, expectedThreadId) {
  const thread = result.thread;
  if (
    !idOk(thread?.id) ||
    (expectedThreadId && thread.id !== expectedThreadId) ||
    result.model !== MODEL ||
    result.modelProvider !== "openai" ||
    result.reasoningEffort !== EFFORT ||
    !standardTier(result.serviceTier) ||
    result.approvalPolicy !== "never" ||
    result.sandbox?.type !== "readOnly" ||
    result.sandbox.networkAccess !== false
  ) {
    throw unavailable("Codex did not confirm the requested Persistent model and read-only policy; no prompt sent");
  }
  if (expectedThreadId && thread.status?.type !== "idle") {
    throw unavailable("The saved thread is not idle; no new prompt sent");
  }
  return thread.id;
}

async function executeTurn(wire, { threadId, prompt, cwd, signal, emit }) {
  let turnId;
  let interrupted = false;
  let refusal;
  let interruptDeadline;
  const waiting = [];
  const observe = (frame) => {
    if (frame.params?.threadId !== threadId && frame.method !== "account/updated") return;
    if (waiting.length >= MAX_QUEUED) throw unavailable("Too many early companion turn events");
    waiting.push(frame);
  };
  signal?.throwIfAborted();
  try {
    // After sending, learn the ID even if the operator presses Ctrl+C
    // immediately. We never submit another turn when a response is uncertain.
    const started = await wire.call(
      "turn/start",
      {
        threadId,
        input: [{ type: "text", text: prompt, text_elements: [] }],
        model: MODEL,
        effort: EFFORT,
        cwd,
        approvalPolicy: "never",
        sandboxPolicy: readOnly,
        environments: [],
        serviceTierForTurn: "default",
      },
      { observe },
    );
    turnId = started.turn?.id;
    if (!idOk(turnId)) throw unavailable("Invalid companion turn ID");
    emit({ type: "started", threadId, turnId });
    for (;;) {
      if (waiting.length === 0 && (refusal || signal?.aborted) && !interrupted) {
        interrupted = true;
        interruptDeadline = AbortSignal.timeout(wire.controlMs);
        try {
          await wire.call("turn/interrupt", { threadId, turnId }, { signal: interruptDeadline, observe });
        } catch (error) {
          // A real terminal event may win the race against interrupt.
          if (!waiting.some((frame) => frame.method === "turn/completed" && frame.params?.turn?.id === turnId))
            throw error;
        }
      }
      let frame;
      try {
        frame = waiting.shift() ?? (await wire.next(interruptDeadline ?? signal));
      } catch (error) {
        if (!interrupted && signal?.aborted && error === signal.reason) continue;
        throw error;
      }
      const p = frame.params;
      if (frame.method === "account/updated" && !chatgptAuth(p?.authMode)) {
        refusal = "subscription changed";
        continue;
      }
      if (p?.threadId !== threadId) continue;
      if (frame.method === "model/rerouted" && p.turnId === turnId && p.toModel !== MODEL) {
        refusal = "model rerouted";
      } else if (
        frame.method === "item/agentMessage/delta" &&
        p.turnId === turnId &&
        idOk(p.itemId) &&
        typeof p.delta === "string" &&
        !refusal &&
        !signal?.aborted
      ) {
        emit({ type: "text_delta", threadId, turnId, itemId: p.itemId, text: p.delta });
      } else if (frame.method === "turn/completed" && p.turn?.id === turnId) {
        const status = p.turn?.status;
        if (!["completed", "interrupted", "failed"].includes(status))
          throw unavailable("Invalid companion terminal state");
        if (refusal) {
          emit({ type: "finished", threadId, turnId, status: "failed", reason: refusal });
          return 1;
        }
        emit({ type: "finished", threadId, turnId, status });
        return status === "completed" ? 0 : status === "interrupted" ? 130 : 1;
      }
    }
  } catch {
    emit({ type: "finished", threadId, turnId: idOk(turnId) ? turnId : null, status: "unknown" });
    throw unavailable(
      "Codex turn outcome unconfirmed; it was not retried. Reopen a saved idle thread only with a new prompt.",
    );
  }
}

export async function runCodexPersistent(
  options,
  {
    signal,
    emit = (value) => process.stdout.write(JSON.stringify(value) + "\n"),
    spawnChild = spawn,
    controlMs = CONTROL_MS,
  } = {},
) {
  const { check, prompt, resume } = options;
  if (
    !(check === true && !prompt && !resume) &&
    (check || typeof prompt !== "string" || !prompt.trim() || (resume !== undefined && !idOk(resume)))
  ) {
    throw unavailable("Pass --check alone, or one nonempty explicit prompt and an optional valid thread ID");
  }
  signal?.throwIfAborted();
  const profile = await localProfile(options);
  const cwd = await mkdtemp(join(tmpdir(), "minar-persistent-"));
  let wire;
  try {
    wire = new AppServerWire(launchAppServer(profile, cwd, spawnChild), controlMs);
    await verifyCapability(wire, signal);
    emit({ type: "capability", model: MODEL, effort: EFFORT, transport: TRANSPORT, auth: "chatgpt" });
    if (check) return 0;

    const settings = {
      model: MODEL,
      modelProvider: "openai",
      serviceTier: "default",
      cwd,
      sandbox: "read-only",
      approvalPolicy: "never",
      config: { model_reasoning_effort: EFFORT },
    };
    const result = resume
      ? await wire.call("thread/resume", { ...settings, threadId: resume, excludeTurns: true }, { signal })
      : await wire.call("thread/start", settings, { signal });
    const threadId = validateThread(result, resume);
    emit({ type: "thread", threadId });
    await assertSubscription(wire, { signal });
    return await executeTurn(wire, { threadId, prompt, cwd, signal, emit });
  } finally {
    try {
      await wire?.close();
    } finally {
      await rm(cwd, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
    }
  }
}

const usage =
  "Usage: node scripts/codex-persistent.mjs --codex-bin ABSOLUTE_PATH --codex-home ABSOLUTE_PATH " +
  '(--check | [--resume THREAD_ID] -- "prompt")';
function parse(args) {
  const out = {};
  for (let i = 0; i < args.length; i++) {
    const option = args[i];
    if (option === "--" && args.length === i + 2) {
      out.prompt = args[i + 1];
      break;
    }
    if (option === "--check" && !out.check) {
      out.check = true;
      continue;
    }
    if (option === "--host-stdio" && !out.host) {
      out.host = true;
      continue;
    }
    const key = { "--codex-bin": "binary", "--codex-home": "home", "--resume": "resume" }[option];
    if (!key || out[key] !== undefined || !args[i + 1] || args[i + 1].startsWith("--")) throw unavailable(usage);
    out[key] = args[++i];
  }
  if (!out.binary || !out.home) throw unavailable(usage);
  if (out.host && (out.check || out.resume || out.prompt)) throw unavailable(usage);
  return out;
}

// Used only by the opt-in Minar host. Prompts go through a private pipe, never
// command-line arguments. EOF means the supervising host disappeared.
async function hostInput(options, cancelled) {
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  try {
    const iterator = input[Symbol.asyncIterator]();
    const first = await iterator.next();
    if (first.done || first.value.length > 65_536) throw unavailable("Invalid companion input");
    const request = JSON.parse(first.value);
    if (typeof request?.prompt !== "string" || Object.keys(request).length !== 1) {
      throw unavailable("Invalid companion input");
    }
    const watch = iterator.next().then(
      () => cancelled.abort(),
      () => cancelled.abort(),
    );
    try {
      return await runCodexPersistent({ ...options, prompt: request.prompt }, { signal: cancelled.signal });
    } catch (error) {
      if (cancelled.signal.aborted && error === cancelled.signal.reason) {
        process.stdout.write('{"type":"cancelled_before_send"}\n');
        return 130;
      }
      throw error;
    } finally {
      input.close();
      process.stdin.destroy();
      await watch;
    }
  } finally {
    input.close();
  }
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  const args = process.argv.slice(2);
  if (args.length === 1 && (args[0] === "--help" || args[0] === "-h")) {
    console.log(usage);
  } else {
    const cancelled = new AbortController();
    const stop = () => cancelled.abort();
    process.on("SIGINT", stop);
    try {
      const options = parse(args);
      process.exitCode = options.host
        ? await hostInput(options, cancelled)
        : await runCodexPersistent(options, { signal: cancelled.signal });
    } catch (error) {
      console.error(
        cancelled.signal.aborted && error === cancelled.signal.reason
          ? "Stopped before sending a turn."
          : error.code
            ? "The local companion could not be opened."
            : error.message,
      );
      process.exitCode = cancelled.signal.aborted && error === cancelled.signal.reason ? 130 : 1;
    } finally {
      process.off("SIGINT", stop);
    }
  }
}
