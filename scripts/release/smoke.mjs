// Tries an unpacked release the way a user meets it: from an empty directory, with an empty home, without the repository.
//
//   node scripts/release/smoke.mjs <harness> [<link to it>]
//
// Starts the server, loads the page, lets a model of its own make a turn that uses a tool, stops the server and starts it
// again, through the link if there is one. Leaves nothing behind.

import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const LIMIT = 60_000;
const NOTE = "a file that only the tool can read";
const ANSWER = "The note was read.";
const run = promisify(execFile);

const [program, link = program] = process.argv.slice(2).map((path) => resolve(path));
const work = realpathSync(mkdtempSync(join(tmpdir(), "minar-smoke-")));
const [empty, home, project] = ["empty", "home", "project"].map((name) => join(work, name));
for (const dir of [empty, home, project]) mkdirSync(dir);
writeFileSync(join(project, "note.txt"), NOTE);

/** A model that asks for one tool call and then answers. */
const model = createServer(async (request, response) => {
  let body = "";
  for await (const part of request) body += part;
  const { messages = [] } = JSON.parse(body || "{}");
  const result = messages.find((message) => message.role === "tool");
  if (result) toolResults.push(JSON.stringify(result.content));
  const call = { name: "run_code", arguments: JSON.stringify({ code: "return (await h.read('note.txt')).content" }) };
  const delta = result
    ? { content: ANSWER }
    : { tool_calls: [{ index: 0, id: "call_1", type: "function", function: call }] };
  const send = (choice) =>
    response.write(`data: ${JSON.stringify({ id: "smoke", choices: [{ index: 0, ...choice }] })}\n\n`);
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  send({ delta, finish_reason: null });
  send({ delta: {}, finish_reason: result ? "stop" : "tool_calls" });
  response.end("data: [DONE]\n\n");
});
const toolResults = [];

async function listen(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}

async function freePort() {
  const server = createServer();
  const port = await listen(server);
  server.close();
  await once(server, "close");
  return port;
}

const modelPort = await listen(model);
const port = await freePort();
const url = `http://127.0.0.1:${port}`;
const env = { ...process.env, HARNESS_HOME: home, SMOKE_KEY: "key" };
const primary = { provider_id: "smoke", model_id: "smoke-model", default_thinking: "off" };
writeFileSync(
  join(home, "config.json"),
  JSON.stringify({
    schema_version: 17,
    providers: [
      {
        id: "smoke",
        kind: "chat_completions",
        base_url: `http://127.0.0.1:${modelPort}/v1`,
        api_key_env: "SMOKE_KEY",
        models: ["smoke-model"],
      },
    ],
    tiers: Object.fromEntries(["low", "med", "high", "xhigh"].map((tier) => [tier, { primary }])),
  }),
);

let server;
let log = "";

async function harness(...args) {
  const { stdout } = await run(program, args, { cwd: empty, env, timeout: LIMIT });
  return stdout.trim();
}

async function start(path) {
  server = spawn(path, ["serve", "--no-open", "--port", String(port)], {
    cwd: empty,
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  for (const stream of [server.stdout, server.stderr]) stream.on("data", (part) => (log += part));
  const deadline = Date.now() + LIMIT;
  for (;;) {
    assert.equal(server.exitCode, null, "the server ended");
    assert.ok(Date.now() < deadline, "the server does not answer");
    const health = await fetch(url + "/healthz").catch(() => null);
    if (health?.ok) return health.json();
    await new Promise((next) => setTimeout(next, 100));
  }
}

async function stop() {
  const ended = once(server, "exit");
  server.kill("SIGTERM");
  const timer = setTimeout(() => server.kill("SIGKILL"), LIMIT);
  const [code, signal] = await ended;
  clearTimeout(timer);
  // Windows has no signals: kill() just ends the process there.
  if (process.platform !== "win32") assert.deepEqual([code, signal], [0, null], "the server did not stop by itself");
}

async function page() {
  const response = await fetch(url + "/");
  assert.equal(response.status, 200);
  const script = (await response.text()).match(/<script[^>]* src="([^"]+)"/)?.[1];
  assert.ok(script, "the page has no script");
  assert.equal((await fetch(new URL(script, url))).status, 200, "the script of the page is missing");
}

const steps = {
  "the manifest names the commit of the program": async () => {
    const { commit } = JSON.parse(readFileSync(join(dirname(realpathSync(program)), "deploy-release.json"), "utf8"));
    assert.match(await harness("--version"), new RegExp(commit));
  },
  "the bridge scripts load": async () => {
    const root = dirname(realpathSync(program));
    // Without its packages (npm ci) the bridge of Claude cannot load.
    const packages = existsSync(join(root, "bridge/claude/node_modules"));
    for (const script of ["bridge/mcp/harness-tools.mjs", "bridge/claude/models.mjs", "bridge/claude/main.mjs"]) {
      if (script.startsWith("bridge/claude") && !packages) continue;
      const load = `await import(${JSON.stringify(pathToFileURL(join(root, script)).href)})`;
      await run(process.execPath, ["--input-type=module", "-e", load], { cwd: empty, env, timeout: LIMIT });
    }
  },
  "the server starts and serves the page": async () => {
    const health = await start(program);
    assert.match(await harness("--version"), new RegExp(health.backend_commit));
    await page();
  },
  "a turn uses a tool and answers": async () => {
    const created = await harness("session", "create", "--cwd", project, "--json", "--url", url, "--no-autostart");
    session = JSON.parse(created).session_id;
    const answer = await harness("run", "Read the note.", "--session", session, "--json", "--no-stream", "--url", url);
    assert.ok(answer.includes(ANSWER), "no answer in: " + answer);
    assert.ok(
      toolResults.some((result) => result.includes(NOTE)),
      "the tool result has no note: " + toolResults,
    );
  },
  "the server stops when it is told to": stop,
  "it starts again through a link and knows the session": async () => {
    await start(link);
    await page();
    assert.ok((await harness("sessions", "--url", url)).includes(session), "the session is gone");
    await stop();
  },
};
let session;

try {
  for (const [name, step] of Object.entries(steps)) {
    const began = Date.now();
    await step().catch((error) => {
      throw new Error(`${name}: ${error.stderr || error.message}\n--- log of the server\n${log}`);
    });
    console.log(`ok: ${name} (${Date.now() - began} ms)`);
  }
} finally {
  if (server?.exitCode === null) server.kill("SIGKILL");
  model.close();
  model.closeAllConnections();
  rmSync(work, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
}
