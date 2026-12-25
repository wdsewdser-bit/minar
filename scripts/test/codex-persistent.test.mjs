// Actual child processes speaking only the public protocol; no real Codex,
// account, tokens, model call, profile, workspace, or network is used.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS } from "../../bridge/test/child.mjs";
import { runCodexPersistent } from "../codex-persistent.mjs";

const fake = fileURLToPath(new URL("./fixtures/codex-persistent-app-server.mjs", import.meta.url));
const cli = fileURLToPath(new URL("../codex-persistent.mjs", import.meta.url));
const target = "gpt-6.3-astra";
function setup(t, mode) {
  const home = mkdtempSync(join(tmpdir(), "minar-codex-profile-"));
  const audit = join(home, "fixture.ndjson");
  const events = [];
  const signal = new AbortController();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  return {
    home,
    events,
    signal,
    requestLog: () =>
      readFileSync(audit, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line)),
    run: (options = {}, emit) =>
      runCodexPersistent(
        { binary: process.execPath, home, ...options },
        {
          controlMs: HANG_MS,
          interruptMs: mode === "cancel-unconfirmed" ? 750 : HANG_MS,
          signal: signal.signal,
          emit: (event) => {
            events.push(event);
            emit?.(event);
          },
          spawnChild: (binary, args, opts) => {
            assert.equal(binary, realpathSync(process.execPath));
            assert.equal(opts.shell, false);
            assert.equal(opts.env.CODEX_HOME, realpathSync(home));
            assert.equal(opts.env.OPENAI_API_KEY, undefined);
            assert.equal(opts.env.OPENAI_BASE_URL, undefined);
            return spawn(process.execPath, [fake, mode, audit, ...args], opts);
          },
        },
      ),
  };
}

test("CLI help is local and a real check only advertises the exact live model from the companion", async (t) => {
  const help = spawnSync(process.execPath, [cli, "--help"], { encoding: "utf8" });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /--codex-bin ABSOLUTE_PATH/);
  const f = setup(t, "paginate");
  assert.equal(await f.run({ check: true }), 0);
  assert.deepEqual(f.events, [
    { type: "capability", model: target, effort: "persistent", transport: "codex-app-server", auth: "chatgpt" },
  ]);
  assert.deepEqual(
    f.requestLog().map((x) => x.method),
    ["initialize", "initialized", "modelProvider/list", "account/read", "model/list", "model/list"],
  );
});

test("the CLI entry point launches only the explicitly named fake companion", {
  skip:
    process.platform === "win32" && "portable subprocess fixtures cover the library; this executable shim is Unix-only",
}, (t) => {
  const f = setup(t, "run");
  const shim = join(f.home, "fake-codex");
  const audit = join(f.home, "fixture.ndjson");
  const lines = [
    "#!" + process.execPath,
    "process.argv.splice(2, 0, 'run', " + JSON.stringify(audit) + ")",
    "import(" + JSON.stringify(new URL("./fixtures/codex-persistent-app-server.mjs", import.meta.url).href) + ")",
  ];
  writeFileSync(shim, lines.join("\n") + "\n", { mode: 0o700 });
  const run = spawnSync(process.execPath, [cli, "--codex-bin", shim, "--codex-home", f.home, "--", "fixture prompt"], {
    encoding: "utf8",
    timeout: 10_000,
  });
  assert.ifError(run.error);
  assert.equal(run.status, 0, run.stderr);
  const events = run.stdout.trim().split("\n").map(JSON.parse);
  assert.equal(events.at(-1).status, "completed");
  assert.equal(events.find((x) => x.type === "text_delta").text, "fixture answer");
  assert.equal(f.requestLog().filter((x) => x.method === "turn/start").length, 1);
});

test("one native Persistent turn streams only matching deltas and never grants a server approval", async (t) => {
  const f = setup(t, "run");
  assert.equal(await f.run({ prompt: "fixture prompt" }), 0);
  assert.deepEqual(
    f.events.map((x) => x.type),
    ["capability", "thread", "started", "text_delta", "finished"],
  );
  assert.deepEqual(
    f.events.filter((x) => x.type === "text_delta").map((x) => x.text),
    ["fixture answer"],
  );
  assert.equal(f.events.at(-1).status, "completed");
  assert.equal(f.requestLog().filter((x) => x.method === "turn/start").length, 1);
  assert.equal(f.requestLog().find((x) => x.id === "server-approval").error.code, -32601);
  assert.doesNotMatch(JSON.stringify(f.events), /dummy-identity|fixture prompt/);
});

test("resume loads only the named idle thread, and submits a new explicit prompt once", async (t) => {
  const f = setup(t, "resume");
  assert.equal(await f.run({ prompt: "fixture prompt", resume: "fixture-thread" }), 0);
  const methods = f.requestLog().map((x) => x.method);
  assert.equal(methods.includes("thread/start"), false);
  assert.equal(methods.filter((m) => m === "thread/resume").length, 1);
  assert.equal(methods.filter((m) => m === "turn/start").length, 1);
});

for (const [mode, expected] of [
  ["api-key", /no API-key fallback/],
  ["gateway", /no custom endpoint/],
  ["unsupported", /does not currently advertise/],
  ["hidden", /does not currently advertise/],
  ["different-effort", /did not confirm/],
  ["unsafe-sandbox", /did not confirm/],
  ["active", /saved thread is not idle/],
]) {
  test("fails closed before dispatch: " + mode, async (t) => {
    const f = setup(t, mode);
    await assert.rejects(
      f.run({ prompt: "fixture prompt", ...(mode === "active" && { resume: "fixture-thread" }) }),
      expected,
    );
    assert.equal(
      f.requestLog().some((x) => x.method === "turn/start"),
      false,
    );
  });
}

test("a custom profile is rejected before opening any executable", async (t) => {
  const f = setup(t, "unused");
  writeFileSync(join(f.home, "config.toml"), "arbitrary fixture");
  await assert.rejects(f.run({ check: true }), /without a custom config/);
  assert.throws(f.requestLog, { code: "ENOENT" });
});

test("cancelling before send neither starts a turn nor emits an unknown outcome", async (t) => {
  const f = setup(t, "unused");
  await assert.rejects(
    f.run({ prompt: "fixture prompt" }, (ev) => {
      if (ev.type === "thread") f.signal.abort();
    }),
    { name: "AbortError" },
  );
  assert.equal(
    f.requestLog().some((x) => x.method === "turn/start"),
    false,
  );
  assert.equal(
    f.events.some((x) => x.status === "unknown"),
    false,
  );
});

for (const mode of ["cancel", "cancel-unconfirmed"]) {
  test("interrupt must not be reported as confirmed without terminal notification: " + mode, async (t) => {
    const f = setup(t, mode);
    const result = f.run({ prompt: "fixture prompt" }, (ev) => {
      if (ev.type === "started") f.signal.abort();
    });
    if (mode === "cancel") {
      assert.equal(await result, 130);
      assert.equal(f.events.at(-1).status, "interrupted");
    } else {
      await assert.rejects(result, /outcome unconfirmed.*not retried/);
      assert.equal(f.events.at(-1).status, "unknown");
    }
    assert.deepEqual(
      f
        .requestLog()
        .filter((x) => x.method === "turn/interrupt")
        .map((x) => x.params),
      [{ threadId: "fixture-thread", turnId: "fixture-turn" }],
    );
    assert.equal(f.requestLog().filter((x) => x.method === "turn/start").length, 1);
  });
}

test("disconnect after send is unknown, not a replay or a fallback", async (t) => {
  const f = setup(t, "loss");
  await assert.rejects(f.run({ prompt: "fixture prompt" }), /outcome unconfirmed.*not retried/);
  assert.equal(f.events.at(-1).status, "unknown");
  assert.equal(f.requestLog().filter((x) => x.method === "turn/start").length, 1);
});

test("a model reroute is interrupted, with no fallback text or success", async (t) => {
  const f = setup(t, "reroute");
  assert.equal(await f.run({ prompt: "fixture prompt" }), 1);
  assert.equal(f.events.at(-1).status, "failed");
  assert.equal(f.events.at(-1).reason, "model rerouted");
  assert.equal(
    f.events.some((x) => x.type === "text_delta"),
    false,
  );
  assert.equal(f.requestLog().filter((x) => x.method === "turn/interrupt").length, 1);
});
