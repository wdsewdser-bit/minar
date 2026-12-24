// Build harness-cli first, then use MINAR_FIXTURE_HARNESS=/absolute/path/to/harness.
// The real Minar listener, local browser auth, and companion wrapper all run
// with synthetic profiles. The app-server is a stub with no network access.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";

const exe = process.env.MINAR_FIXTURE_HARNESS;
const skip = (!exe && "set MINAR_FIXTURE_HARNESS") || (process.platform === "win32" && "Unix fake executable shim");
const method = "/api/local/codex-persistent";
const fake = new URL("./fixtures/codex-persistent-app-server.mjs", import.meta.url).href;
const sleepUntil = async (check, failure, limit = 10_000) => {
  const end = Date.now() + limit;
  while (Date.now() < end) {
    const got = await check();
    if (got) return got;
    await delay(25);
  }
  throw new Error(failure);
};

test("the Minar local owner can check an exact 6.3 capability, stream, cancel and see unknown without fallback", {
  skip,
  timeout: 38_000,
}, async (t) => {
  const root = mkdtempSync(join(tmpdir(), "minar-persistent-local-fixture-"));
  const data = join(root, "data");
  const codexHome = join(root, "fake profile");
  const codexBin = join(root, "fake-codex");
  const mode = join(root, "mode");
  const audit = join(root, "audit.ndjson");
  mkdirSync(data);
  mkdirSync(codexHome);
  const target = { provider_id: "chatgpt", model_id: "gpt-6.3-astra", default_thinking: "low" };
  const tiers = Object.fromEntries(
    ["low", "med", "high", "xhigh"].map((tier) => [tier, { primary: target, fallback: null }]),
  );
  writeFileSync(join(root, "config.json"), JSON.stringify({ schema_version: 20, providers: [], tiers }));
  writeFileSync(
    codexBin,
    [
      "#!" + process.execPath,
      "import('node:fs').then(({readFileSync}) => {",
      "  process.argv.splice(2, 0, readFileSync(" + JSON.stringify(mode) + ", 'utf8'), " + JSON.stringify(audit) + ")",
      "  return import(" + JSON.stringify(fake) + ")",
      "})",
    ].join("\n") + "\n",
    { mode: 0o700 },
  );

  const socket = createServer();
  socket.listen(0, "127.0.0.1");
  await once(socket, "listening");
  const port = socket.address().port;
  await new Promise((done) => socket.close(done));
  const base = "http://127.0.0.1:" + port;
  const child = spawn(
    resolve(exe),
    ["serve", "--port", String(port), "--auth-dir", root, "--data-dir", data, "--no-open"],
    {
      cwd: root,
      windowsHide: true,
      env: {
        PATH: process.env.PATH ?? "",
        HOME: root,
        USERPROFILE: root,
        CODEX_HOME: root,
        TMPDIR: root,
        TEMP: root,
        NO_PROXY: "127.0.0.1",
        XDG_CONFIG_HOME: root,
      },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  let log = "";
  child.stderr.on("data", (x) => {
    log += x;
  });
  const ended = once(child, "exit");
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await ended;
    rmSync(root, { recursive: true, force: true });
  });
  await sleepUntil(async () => {
    assert.equal(child.exitCode, null, log);
    try {
      return (await fetch(base + "/healthz", { signal: AbortSignal.timeout(500) })).ok;
    } catch {
      return false;
    }
  }, "Minar health did not become ready");
  const origin = { Origin: base };
  const login = await fetch(base + "/auth/local/browser", { method: "POST", headers: origin });
  assert.equal(login.status, 200, await login.clone().text());
  const cookies = login.headers.getSetCookie().map((v) => v.split(";", 1)[0]);
  assert.equal(cookies.length, 2);
  const Cookie = cookies.join("; ");
  const session = await fetch(base + "/auth/session", { headers: { ...origin, Cookie } });
  assert.equal(session.status, 200);
  const csrf = (await session.json()).csrf_token;
  const all = { ...origin, Cookie, "Content-Type": "application/json", "x-harness-csrf": csrf };
  const post = (body, headers = all) =>
    fetch(base + method, { method: "POST", headers, body: JSON.stringify(body), signal: AbortSignal.timeout(4000) });
  const request = async (body) => {
    const reply = await post(body);
    assert.ok(reply.ok, await reply.clone().text());
    return reply.json();
  };
  const status = () => request({ action: "status" });
  const reached = (field, value) =>
    sleepUntil(async () => {
      const result = await status();
      return (field === "check" ? result.check : result.run?.status) === value ? result : null;
    }, "Minar companion did not reach " + value);
  const sentTurns = () =>
    existsSync(audit)
      ? readFileSync(audit, "utf8")
          .trim()
          .split("\n")
          .filter(Boolean)
          .map(JSON.parse)
          .filter((v) => v.method === "turn/start")
      : [];

  assert.equal((await status()).configured, false);
  const profile = join(root, "codex-persistent.json");
  writeFileSync(profile, JSON.stringify({ enabled: true, codex_bin: codexBin, codex_home: codexHome }));
  assert.equal((await status()).check, "unchecked");
  assert.equal(existsSync(audit), false, "status must not start app-server");
  assert.equal((await post({ action: "check" }, { ...all, "x-harness-csrf": "wrong" })).ok, false);
  assert.equal((await post({ action: "check" }, { ...all, Origin: "http://example.invalid" })).ok, false);
  for (const cookie of cookies) assert.equal((await post({ action: "check" }, { ...all, Cookie: cookie })).ok, false);
  assert.equal(existsSync(audit), false, "unauthorized checks must not start app-server");
  assert.equal((await post({ action: "start", prompt: "fixture prompt", request_id: "never-send" })).ok, false);

  writeFileSync(mode, "unsupported");
  await request({ action: "check" });
  assert.equal((await reached("check", "unavailable")).capability, null);
  assert.equal((await post({ action: "start", prompt: "fixture prompt", request_id: "unsupported" })).ok, false);
  assert.equal(sentTurns().length, 0);

  writeFileSync(mode, "run");
  await request({ action: "check" });
  assert.deepEqual((await reached("check", "ready")).capability, {
    model: "gpt-6.3-astra",
    effort: "persistent",
    transport: "codex-app-server",
    auth: "chatgpt",
  });
  assert.equal(
    (await post({ action: "start", request_id: "wrong-params", prompt: "fixture prompt", codex_bin: "ignored" })).ok,
    false,
  );
  const first = { action: "start", prompt: "fixture prompt", request_id: "completed-turn" };
  await request(first);
  assert.equal((await reached("run", "completed")).run.text, "fixture answer");
  await request(first);
  assert.equal(sentTurns().length, 1, "retrying the same request ID must never send again");

  writeFileSync(mode, "cancel");
  await request({ ...first, request_id: "cancel-turn" });
  await reached("run", "running");
  await request({ action: "stop", run_id: "cancel-turn" });
  assert.equal((await reached("run", "interrupted")).run.id, "cancel-turn");

  writeFileSync(mode, "loss");
  await request({ ...first, request_id: "lost-turn" });
  assert.equal((await reached("run", "unknown")).run.id, "lost-turn");
  assert.equal(sentTurns().length, 3);
  for (const turn of sentTurns()) {
    assert.equal(turn.params.model, "gpt-6.3-astra");
    assert.equal(turn.params.effort, "persistent");
  }
  assert.doesNotMatch(log, /fixture prompt|dummy-identity/);
});
