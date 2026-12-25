import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { PassThrough, Readable } from "node:stream";
import test from "node:test";
import { HANG_MS } from "../../bridge/test/child.mjs";
import {
  bindAbort,
  bindIdleTimeout,
  cachedUpstream,
  cliModel,
  DEFAULT_IDLE_TIMEOUT_MS,
  isAgyAuthFailureStderr,
  isCachedBinaryFresh,
  merge,
  relay,
  replaceRequest,
  resolveAccountGeminiDir,
  resolveDefaultAgyBin,
  upstreamEvents,
} from "./protocol.mjs";

test("replace agy defaults and recursively strip only $schema from tools", () => {
  const format = {
    type: ["string", "null"],
    additionalProperties: false,
    properties: {
      x: { oneOf: [{ const: "x", $schema: "draft" }, { anyOf: [{ format: "uri", $ref: "#/$defs/url" }] }] },
    },
    $defs: { url: { type: "string" } },
    default: null,
  };
  const input = {
    contents: [{ role: "user", parts: [{ functionResponse: { name: "f", response: { $schema: "user data" } } }] }],
    tools: [{ functionDeclarations: [{ name: "f", parametersJsonSchema: { $schema: "draft", ...format } }] }],
    generationConfig: { thinkingConfig: { thinkingLevel: "LOW" } },
  };
  const out = replaceRequest(
    {
      project: "p",
      request: { contents: [1], generationConfig: { maxOutputTokens: 10 }, systemInstruction: { parts: [{}] } },
    },
    input,
  );
  assert.equal(out.project, "p");
  assert.deepEqual(out.request.contents, input.contents);
  assert.deepEqual(out.request.generationConfig, input.generationConfig);
  assert.equal(out.request.systemInstruction, undefined);
  delete format.properties.x.oneOf[0].$schema;
  assert.deepEqual(out.request.tools[0].functionDeclarations[0].parametersJsonSchema, format);
  assert.equal(input.tools[0].functionDeclarations[0].parametersJsonSchema.$schema, "draft");
  assert.equal(cliModel("gemini-4-hydrogen", input.generationConfig), "gemini-4-hydrogen-low");
  assert.equal(cliModel("gemini-helium", { thinkingConfig: { thinkingLevel: "HIGH" } }), "gemini-helium-high");
  assert.equal(cliModel("gemini-helium-xhigh"), "gemini-helium-xhigh");
  assert.throws(() => cliModel("gemini-pro-orchestrator"), /UNSUPPORTED_MODEL|Gemini model/);
});

test("preserve opaque signed parts and raw usage across SSE and JSON", async () => {
  const call = { functionCall: { name: "f", id: "new-id", args: {} }, thoughtSignature: "opaque" };
  const a = { candidates: [{ index: 0, content: { role: "model", parts: [call] } }] };
  const b = {
    candidates: [{ index: 0, finishReason: "STOP", content: { parts: [{ text: "ok" }] } }],
    usageMetadata: { promptTokenCount: 200, cachedContentTokenCount: 120, thoughtsTokenCount: 8 },
  };
  const wire = [a, b].map((response) => "data: " + JSON.stringify({ response }) + "\r\n\r\n").join("");
  const events = [];
  for await (const x of upstreamEvents(Readable.from([Buffer.from(wire.slice(0, 77)), Buffer.from(wire.slice(77))])))
    events.push(x.response);
  assert.deepEqual(events, [a, b]);
  const out = {};
  for (const e of events) merge(out, e);
  assert.deepEqual(out.usageMetadata, b.usageMetadata);
  assert.deepEqual(out.candidates[0].content.parts, [call, { text: "ok" }]);
  assert.deepEqual(replaceRequest({}, { contents: [{ role: "model", parts: [call] }] }).request.contents[0].parts, [
    call,
  ]);
});

test("non-streaming merge reuses each output parts array and preserves order", () => {
  const out = {};
  const first = { index: 0, content: { role: "model", parts: [{ text: "first" }] } };
  merge(out, { candidates: [first, { index: 1, content: { parts: [{ text: "other" }] } }] });
  const arrays = out.candidates.map((c) => c.content.parts);
  for (let i = 0; i < 8000; i++)
    merge(out, { candidates: [{ index: i % 2, content: { parts: [{ text: String(i) }] } }] });
  merge(out, { candidates: [{ index: 0, finishReason: "STOP" }] });
  assert.equal(out.candidates[0].content.parts, arrays[0]);
  assert.equal(out.candidates[1].content.parts, arrays[1]);
  assert.equal(out.candidates[0].content.role, "model");
  assert.equal(out.candidates[0].finishReason, "STOP");
  for (let i = 0; i < 8000; i++) assert.equal(arrays[i % 2][1 + Math.floor(i / 2)].text, String(i));
  assert.deepEqual(first.content.parts, [{ text: "first" }]);
});

test("growing history preserves the signed prefix without reusing or accepting a client sessionId", () => {
  const prefix = [{ role: "user", parts: [{ text: "fixed prefix" }] }];
  const first = replaceRequest({ request: { sessionId: "123" } }, { contents: prefix });
  const signed = { role: "model", parts: [{ text: "previous answer", thoughtSignature: "opaque" }] };
  const follow = { role: "user", parts: [{ text: "follow up" }] };
  const second = replaceRequest(
    { request: { sessionId: "456", contents: [{ role: "user", parts: [{ text: "agy marker" }] }] } },
    {
      sessionId: "client supplied",
      contents: [...prefix, signed, follow],
    },
  );
  assert.equal(first.request.sessionId, "123");
  assert.equal(second.request.sessionId, "456");
  assert.deepEqual(second.request.contents, [...first.request.contents, signed, follow]);
});

test("missing signature is forwarded natively, never turned into text or invented", () => {
  const contents = [{ role: "model", parts: [{ functionCall: { id: "unsigned", name: "f" } }] }];
  assert.deepEqual(replaceRequest({}, { contents }).request.contents, contents);
});

test("disconnect aborts upstream and kills only the corresponding child", () => {
  const a = new EventEmitter(),
    b = new EventEmitter(),
    events = [];
  bindAbort(a, { child: 101, abort: () => events.push("abort A") }, (pid) => events.push(pid));
  bindAbort(b, { child: 202, abort: () => events.push("abort B") }, (pid) => events.push(pid));
  a.emit("close");
  a.emit("close");
  b.writableFinished = true;
  b.emit("close");
  assert.deepEqual(events, ["abort A", 101]);
});

test("an upstream that breaks off mid-body ends the relayed response instead of leaving agy waiting", async () => {
  const listen = async (handler) => {
    const s = http.createServer(handler);
    await new Promise((ok) => s.listen(0, "127.0.0.1", ok));
    return s;
  };
  const body = '{"partial":true}';
  const upstream = await listen((req, res) => {
    res.writeHead(200, {
      "content-type": "application/json",
      "content-length": String(req.url === "/cut" ? 1000 : body.length),
    });
    res.write(body);
    if (req.url === "/cut") setTimeout(() => res.socket.destroy(), 20);
    else res.end();
  });
  const gateway = await listen((req, res) => {
    http.get({ host: "127.0.0.1", port: upstream.address().port, path: req.url }, (r) => relay(r, res));
  });
  const get = (path) =>
    new Promise((ok) => {
      http
        .get({ host: "127.0.0.1", port: gateway.address().port, path }, (r) => {
          let text = "";
          r.setEncoding("utf8")
            .on("data", (x) => {
              text += x;
            })
            .on("end", () => ok({ text }))
            .on("error", (e) => ok({ error: e.code }));
        })
        .setTimeout(HANG_MS, () => ok("still waiting"));
    });
  try {
    assert.deepEqual(await get("/whole"), { text: body });
    assert.deepEqual(await get("/cut"), { error: "ECONNRESET" });
  } finally {
    for (const s of [gateway, upstream]) {
      s.closeAllConnections();
      s.close();
    }
  }
});

test("idle timer resets on every upstream chunk and clears on finish without timing out", async () => {
  const res = new EventEmitter();
  const job = { child: 303, abort: () => {} };
  let timeouts = 0;
  const idle = bindIdleTimeout(res, job, 70, () => {
    timeouts++;
  });
  const stream = new PassThrough();
  const received = [];
  const consume = (async () => {
    for await (const ev of upstreamEvents(stream, () => idle.reset())) {
      received.push(ev.response.candidates[0].content.parts[0].text);
    }
  })();
  // 4 chunks spaced 35ms apart = ~140ms total, well past the 70ms idle threshold
  for (const tok of ["a", "b", "c", "d"]) {
    await new Promise((r) => setTimeout(r, 35));
    stream.write(
      "data: " + JSON.stringify({ response: { candidates: [{ content: { parts: [{ text: tok }] } }] } }) + "\n\n",
    );
  }
  stream.end();
  await consume;
  res.writableFinished = true;
  res.emit("finish");
  // Waiting past the idle interval after finish must not fire the timer
  await new Promise((r) => setTimeout(r, 100));
  assert.equal(timeouts, 0);
  assert.deepEqual(received, ["a", "b", "c", "d"]);
});

test("idle timer fires AGY_TIMEOUT after idle expiry, aborts upstream, and kills child", async () => {
  const res = new EventEmitter();
  const actions = [];
  const stream = new PassThrough();
  const job = {
    child: 404,
    abort: () => {
      actions.push("abort");
      stream.destroy();
    },
  };
  bindAbort(res, job, (pid) => actions.push(["abort-kill", pid]));
  const idle = bindIdleTimeout(res, job, 60, () => {
    job.timedOut = true;
    try {
      job.abort?.();
    } finally {
      if (job.child) actions.push(["kill", job.child]);
    }
    actions.push(["fail", 504, "AGY_TIMEOUT"]);
  });
  const seen = [];
  const consume = (async () => {
    try {
      for await (const ev of upstreamEvents(stream, () => idle.reset())) {
        seen.push(ev.response.n);
      }
    } catch {}
  })();
  // Emit one chunk at 35ms to reset the 60ms idle timer, then go silent
  await new Promise((r) => setTimeout(r, 35));
  stream.write("data: " + JSON.stringify({ response: { n: 1 } }) + "\n\n");
  // At +40ms from start (5ms after chunk), timeout must NOT have fired yet
  await new Promise((r) => setTimeout(r, 30));
  assert.deepEqual(actions, []);
  // Wait for idle expiry (~60ms after chunk at 35ms)
  await new Promise((r) => setTimeout(r, 80));
  await consume;
  assert.equal(job.timedOut, true);
  assert.deepEqual(actions, ["abort", ["kill", 404], ["fail", 504, "AGY_TIMEOUT"]]);
  assert.deepEqual(seen, [1]);
  // Closing res afterwards must not double-kill via bindAbort
  res.emit("close");
  assert.deepEqual(actions, ["abort", ["kill", 404], ["fail", 504, "AGY_TIMEOUT"]]);
});

test("idle timer clears on close before expiry", async () => {
  const res = new EventEmitter();
  const job = {};
  let fired = 0;
  bindIdleTimeout(res, job, 40, () => {
    fired++;
  });
  await new Promise((r) => setTimeout(r, 10));
  res.emit("close");
  await new Promise((r) => setTimeout(r, 70));
  assert.equal(fired, 0);
});

test("isCachedBinaryFresh checks existence, non-zero size, and mtime against sources", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-cache-"));
  try {
    const mainGo = path.join(dir, "main.go");
    const goMod = path.join(dir, "go.mod");
    const bin = path.join(dir, "upstream.exe");
    fs.writeFileSync(mainGo, "package main\n");
    fs.writeFileSync(goMod, "module test\n");
    const t0 = new Date("2026-01-01T00:00:10Z");
    const t1 = new Date("2026-01-01T00:00:20Z");
    const t2 = new Date("2026-01-01T00:00:30Z");
    fs.utimesSync(mainGo, t0, t0);
    fs.utimesSync(goMod, t0, t0);

    assert.equal(isCachedBinaryFresh(bin, [mainGo, goMod]), false);

    fs.writeFileSync(bin, "");
    fs.utimesSync(bin, t1, t1);
    assert.equal(isCachedBinaryFresh(bin, [mainGo, goMod]), false);

    fs.writeFileSync(bin, "binary-bytes");
    fs.utimesSync(bin, t1, t1);
    assert.equal(isCachedBinaryFresh(bin, [mainGo, goMod]), true);

    fs.utimesSync(mainGo, t2, t2);
    assert.equal(isCachedBinaryFresh(bin, [mainGo, goMod]), false);

    fs.utimesSync(mainGo, t0, t0);
    fs.utimesSync(goMod, t2, t2);
    assert.equal(isCachedBinaryFresh(bin, [mainGo, goMod]), false);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("releases with the same Go sources share one build, also when they start together", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-build-"));
  try {
    const state = path.join(dir, "state");
    fs.mkdirSync(state);
    const release = (name, files) => {
      const to = path.join(dir, name);
      fs.mkdirSync(to);
      for (const [file, text] of Object.entries(files)) fs.writeFileSync(path.join(to, file), text);
      return to;
    };
    let builds = 0;
    const build = async (out) => {
      builds++;
      fs.writeFileSync(out, "half");
      await new Promise((r) => setTimeout(r, 30));
      fs.writeFileSync(out, "whole");
    };
    const source = { "go.mod": "module forwarder\n", "main.go": "package main\n" };
    const first = await cachedUpstream(state, release("a", source), build);
    // Every release copies the sources again, so they are newer than the binary built before.
    const later = release("b", { ...source, "main_test.go": "package main // not part of the binary\n" });
    const soon = new Date(Date.now() + 60_000);
    for (const file of fs.readdirSync(later)) fs.utimesSync(path.join(later, file), soon, soon);
    assert.equal(await cachedUpstream(state, later, build), first);
    assert.equal(builds, 1);

    const changed = { ...source, "main.go": "package main // changed\n" };
    const racing = await Promise.all([1, 2, 3].map((n) => cachedUpstream(state, release("c" + n, changed), build)));
    assert.equal(new Set(racing).size, 1);
    assert.notEqual(racing[0], first);
    assert.equal(fs.readFileSync(racing[0], "utf8"), "whole");
    assert.deepEqual(fs.readdirSync(state).sort(), [first, racing[0]].map((file) => path.basename(file)).sort());
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("without a usable Go the forwarder left by an earlier version still runs", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-nogo-"));
  try {
    fs.writeFileSync(path.join(dir, "main.go"), "package main\n");
    const noGo = async () => {
      throw Error("Could not execute Go (go on PATH): spawn go ENOENT");
    };
    await assert.rejects(cachedUpstream(dir, dir, noGo, ".exe"), /Could not execute Go/);
    const legacy = path.join(dir, "upstream.exe");
    fs.writeFileSync(legacy, "earlier");
    const newer = new Date(Date.now() + 60_000);
    fs.utimesSync(legacy, newer, newer);
    assert.equal(await cachedUpstream(dir, dir, noGo, ".exe"), legacy);
    // Being newer does not prove it was built from these sources, so Go wins when it works.
    const built = await cachedUpstream(dir, dir, async (out) => fs.writeFileSync(out, "current"), ".exe");
    assert.equal(fs.readFileSync(built, "utf8"), "current");
    assert.equal(await cachedUpstream(dir, dir, noGo, ".exe"), built);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("resolveDefaultAgyBin scans Windows MSIX LocalCache and picks newest mtime", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-bin-"));
  try {
    const msix = path.join(dir, "Packages", "Claude_testpkg", "LocalCache", "Local", "agy", "bin", "agy.exe");
    fs.mkdirSync(path.dirname(msix), { recursive: true });
    fs.writeFileSync(msix, "msix");
    assert.equal(resolveDefaultAgyBin({ LOCALAPPDATA: dir }, "win32"), msix);

    const direct = path.join(dir, "agy", "bin", "agy.exe");
    fs.mkdirSync(path.dirname(direct), { recursive: true });
    fs.writeFileSync(direct, "direct");
    const older = new Date("2026-01-01T00:00:10Z");
    const newer = new Date("2026-01-01T00:00:20Z");
    fs.utimesSync(direct, older, older);
    fs.utimesSync(msix, newer, newer);
    assert.equal(resolveDefaultAgyBin({ LOCALAPPDATA: dir }, "win32"), msix);

    fs.utimesSync(direct, newer, newer);
    fs.utimesSync(msix, older, older);
    assert.equal(resolveDefaultAgyBin({ LOCALAPPDATA: dir }, "win32"), direct);
    assert.equal(
      resolveDefaultAgyBin({ AGY_GW_BIN: "C:\\custom\\agy.exe", LOCALAPPDATA: dir }, "win32"),
      "C:\\custom\\agy.exe",
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("resolveAccountGeminiDir validates slot names and resolves inside accounts root", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-acc-"));
  try {
    const slotDir = path.join(root, "acc-1a2b3c4d");
    fs.mkdirSync(slotDir);
    assert.equal(resolveAccountGeminiDir(root, undefined), null);
    assert.equal(resolveAccountGeminiDir(root, ""), null);
    assert.equal(resolveAccountGeminiDir(root, "  "), null);
    assert.equal(resolveAccountGeminiDir(root, "acc-1a2b3c4d"), slotDir);
    assert.throws(
      () => resolveAccountGeminiDir(root, "../outside"),
      (e) => e.code === "INVALID_ACCOUNT" && e.status === 400,
    );
    assert.throws(
      () => resolveAccountGeminiDir(root, "a/b"),
      (e) => e.code === "INVALID_ACCOUNT" && e.status === 400,
    );
    assert.throws(
      () => resolveAccountGeminiDir(root, "a\\b"),
      (e) => e.code === "INVALID_ACCOUNT" && e.status === 400,
    );
    assert.throws(
      () => resolveAccountGeminiDir(root, "missing-slot"),
      (e) => e.code === "ACCOUNT_NOT_FOUND" && e.status === 404,
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("isAgyAuthFailureStderr detects unauthenticated CLI stderr", () => {
  assert.equal(isAgyAuthFailureStderr("Authentication required. Please visit the URL to log in:"), true);
  assert.equal(isAgyAuthFailureStderr("Not signed in: sign in from the conversation"), true);
  assert.equal(isAgyAuthFailureStderr("oauth2: invalid_grant"), true);
  assert.equal(isAgyAuthFailureStderr("normal stderr warning"), false);
});

test("DEFAULT_IDLE_TIMEOUT_MS strictly wraps Go 300s ResponseHeaderTimeout", () => {
  assert.equal(DEFAULT_IDLE_TIMEOUT_MS, 315_000);
});
