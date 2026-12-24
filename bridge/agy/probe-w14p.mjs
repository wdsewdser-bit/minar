// W14p 前置探针：agy acp / 插话(steer) / 取消(cancel) / /usage
// 用法: node bridge/agy/probe-w14p.mjs [usage|acp|steer|cancel|all]
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const FIX_DIR = path.join(HERE, "fixtures", "w14p");
fs.mkdirSync(FIX_DIR, { recursive: true });

const HOME = os.homedir();
const AGY = process.env.AGY_EXE || path.join(process.env.LOCALAPPDATA, "agy", "bin", "agy.exe");
const MODEL = process.env.PROBE_MODEL || "gemini-4-hydrogen-medium";
const WORK = fs.mkdtempSync(path.join(os.tmpdir(), "agyw14p-"));

const AGENT = "harness-probe";
const agentFile = path.join(HOME, ".gemini", "config", "agents", AGENT, "agent.md");
fs.mkdirSync(path.dirname(agentFile), { recursive: true });
fs.writeFileSync(
  agentFile,
  [
    "---",
    `name: ${AGENT}`,
    "description: harness w14p probe (auto-generated)",
    "mainAgent: true",
    "excludeDefaultComponents: true",
    "---",
    "You are a terse test assistant. Follow instructions literally and concisely. Never call tools.",
    "",
  ].join("\n"),
);

function sanitize(val) {
  let s = typeof val === "string" ? val : JSON.stringify(val);
  const homeEsc = HOME.replace(/\\/g, "\\\\");
  const workEsc = WORK.replace(/\\/g, "\\\\");
  s = s.split(HOME).join("<HOME>").split(homeEsc).join("<HOME>");
  s = s.split(WORK).join("<WORK>").split(workEsc).join("<WORK>");
  s = s.replace(/ya29\.[A-Za-z0-9_-]+/g, "<REDACTED_TOKEN>");
  s = s.replace(/AIza[A-Za-z0-9_-]{20,}/g, "<REDACTED_KEY>");
  return typeof val === "string" ? s : JSON.parse(s);
}

function saveFixture(name, data) {
  const p = path.join(FIX_DIR, name);
  if (Array.isArray(data)) {
    fs.writeFileSync(p, data.map((x) => JSON.stringify(sanitize(x))).join("\n") + "\n");
  } else {
    fs.writeFileSync(p, JSON.stringify(sanitize(data), null, 2) + "\n");
  }
}

function startAcp(extraArgs = []) {
  const child = spawn(AGY, ["acp", "--stdio", "--agent", AGENT, "--dangerously-skip-permissions", ...extraArgs], {
    cwd: WORK,
    windowsHide: true,
  });
  let buf = "";
  let nextId = 1;
  const pending = new Map();
  const log = [];
  const listeners = new Set();
  let stderr = "";

  child.stdout.on("data", (d) => {
    buf += d;
    let i;
    while ((i = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, i).trim();
      buf = buf.slice(i + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        msg = { raw: line };
      }
      log.push({ dir: "in", ts: Date.now(), msg });
      if (msg.id !== undefined && pending.has(msg.id)) {
        const { resolve } = pending.get(msg.id);
        pending.delete(msg.id);
        resolve(msg);
      }
      for (const fn of listeners) fn(msg);
    }
  });
  child.stderr.on("data", (d) => {
    stderr += d;
  });

  function request(method, params, timeoutMs = 45000) {
    const id = nextId++;
    const payload = { jsonrpc: "2.0", id, method, params };
    log.push({ dir: "out", ts: Date.now(), msg: payload });
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        if (pending.has(id)) {
          pending.delete(id);
          reject(new Error(`ACP timeout on ${method} (id=${id})`));
        }
      }, timeoutMs);
      pending.set(id, {
        resolve: (m) => {
          clearTimeout(t);
          resolve(m);
        },
      });
      child.stdin.write(JSON.stringify(payload) + "\n");
    });
  }

  function notify(method, params) {
    const payload = { jsonrpc: "2.0", method, params };
    log.push({ dir: "out", ts: Date.now(), msg: payload });
    child.stdin.write(JSON.stringify(payload) + "\n");
  }

  function onMsg(fn) {
    listeners.add(fn);
    return () => listeners.delete(fn);
  }

  function close() {
    try {
      child.kill();
    } catch {}
  }

  return { child, request, notify, onMsg, log, getStderr: () => stderr, close };
}

function runCli(prompt, { conversation = null, model = MODEL, killAfterFirstChunk = false } = {}) {
  return new Promise((resolve) => {
    const args = [
      `--print=${prompt}`,
      "--output-format",
      "stream-json",
      "--agent",
      AGENT,
      "--dangerously-skip-permissions",
      "--model",
      model,
    ];
    if (conversation) args.push("--conversation", conversation);
    const child = spawn(AGY, args, { cwd: WORK, windowsHide: true });
    let buf = "";
    const events = [];
    let err = "";
    let killed = false;
    child.stdin.end();
    child.stdout.on("data", (d) => {
      buf += d;
      let i;
      while ((i = buf.indexOf("\n")) >= 0) {
        const line = buf.slice(0, i).trim();
        buf = buf.slice(i + 1);
        if (!line) continue;
        let ev;
        try {
          ev = JSON.parse(line);
        } catch {
          ev = { raw: line };
        }
        events.push(ev);
        if (
          killAfterFirstChunk &&
          !killed &&
          ev?.event === "step_update" &&
          ev?.step_update?.step_type === "agent_response" &&
          ev?.step_update?.text_delta
        ) {
          killed = true;
          setTimeout(() => {
            try {
              child.kill("SIGTERM");
            } catch {}
          }, 50);
        }
      }
    });
    child.stderr.on("data", (d) => {
      err += d;
    });
    child.on("close", (code, signal) => {
      let conv = null;
      let text = "";
      for (const e of events) {
        conv = conv || e.conversation_id || e.conversationId || e.step_update?.conversation_id || null;
        if (
          e?.event === "step_update" &&
          e?.step_update?.step_type === "agent_response" &&
          typeof e.step_update.text_delta === "string"
        ) {
          text += e.step_update.text_delta;
        }
      }
      resolve({
        code,
        signal,
        killed,
        conversation: conv,
        text,
        eventCount: events.length,
        events,
        stderr: err.slice(-300),
      });
    });
  });
}

const S = {
  async usage() {
    const r = spawnSync(AGY, ["--print=/usage", "--output-format", "json"], {
      encoding: "utf8",
      windowsHide: true,
      timeout: 60000,
    });
    let parsed = null;
    try {
      parsed = JSON.parse(r.stdout);
    } catch {
      parsed = { raw: r.stdout };
    }
    saveFixture("usage.json", parsed);
    const groups = parsed?.command?.data?.groups?.map((g) => ({
      name: g.name,
      buckets: g.buckets?.map((b) => ({
        id: b.id,
        window: b.window,
        remaining_fraction: b.remaining_fraction,
        reset_time: b.reset_time,
      })),
    }));
    console.log(JSON.stringify({ test: "usage", code: r.status, groups }));
  },

  async acp() {
    const acp = startAcp();
    try {
      const init = await acp.request("initialize", {
        protocolVersion: 1,
        clientCapabilities: {},
        clientInfo: { name: "harness-w14p", version: "0.1.0" },
      });
      const sess = await acp.request("session/new", { cwd: WORK, mcpServers: [] });
      const sessionId = sess.result?.sessionId;
      let setModel = null;
      if (sessionId) {
        setModel = await acp.request("session/set_model", { sessionId, modelId: MODEL });
      }
      const updates = [];
      const off = acp.onMsg((m) => {
        if (m.method === "session/update") updates.push(m.params);
      });
      const promptRes = await acp.request("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Reply with exactly: OK" }],
      });
      off();
      saveFixture("acp-turn.jsonl", acp.log);
      const updateTypes = [
        ...new Set(updates.map((u) => u?.update?.sessionUpdate || Object.keys(u?.update || {}).join(","))),
      ];
      console.log(
        JSON.stringify({
          test: "acp",
          initOk: !!init.result,
          sessionId,
          setModelRes: setModel,
          promptRes,
          updateCount: updates.length,
          updateTypes,
        }),
      );
    } finally {
      acp.close();
    }
  },

  async steer() {
    // 1) Test concurrent session/prompt in ACP while first is running
    const acp = startAcp();
    try {
      await acp.request("initialize", {
        protocolVersion: 1,
        clientCapabilities: {},
        clientInfo: { name: "harness-w14p", version: "0.1.0" },
      });
      const sess = await acp.request("session/new", { cwd: WORK, mcpServers: [] });
      const sessionId = sess.result.sessionId;
      await acp.request("session/set_model", { sessionId, modelId: MODEL });

      let firstChunkSeen = false;
      let secondPromise = null;
      const off = acp.onMsg((m) => {
        if (
          !firstChunkSeen &&
          m.method === "session/update" &&
          m.params?.update?.sessionUpdate === "agent_message_chunk"
        ) {
          firstChunkSeen = true;
          secondPromise = acp.request("session/prompt", {
            sessionId,
            prompt: [{ type: "text", text: "STEER_NOW: Reply with only STEERED." }],
          });
        }
      });

      const firstRes = await acp.request("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "List 25 different fruits, one per line." }],
      });
      off();
      if (!secondPromise) {
        secondPromise = acp.request("session/prompt", {
          sessionId,
          prompt: [{ type: "text", text: "STEER_NOW: Reply with only STEERED." }],
        });
      }
      const secondRes = await secondPromise;
      saveFixture("acp-steer.jsonl", acp.log);
      console.log(
        JSON.stringify({
          test: "steer_acp",
          firstChunkSeen,
          firstRes,
          secondRes,
        }),
      );
    } finally {
      acp.close();
    }
  },

  async cancel() {
    // A) ACP session/cancel + follow-up in same session + session/load in new ACP process
    const acp = startAcp();
    let sessionId = null;
    try {
      await acp.request("initialize", {
        protocolVersion: 1,
        clientCapabilities: {},
        clientInfo: { name: "harness-w14p", version: "0.1.0" },
      });
      const sess = await acp.request("session/new", { cwd: WORK, mcpServers: [] });
      sessionId = sess.result.sessionId;
      await acp.request("session/set_model", { sessionId, modelId: MODEL });

      // Turn 1: plant context
      const t1 = await acp.request("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Remember the code word ALPHA7. Reply OK." }],
      });

      // Turn 2: start a longish turn and cancel on first chunk
      let cancelled = false;
      const off = acp.onMsg((m) => {
        if (!cancelled && m.method === "session/update" && m.params?.update?.sessionUpdate === "agent_message_chunk") {
          cancelled = true;
          acp.notify("session/cancel", { sessionId });
        }
      });
      const t2 = await acp.request("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "Write a 60-word paragraph about clouds." }],
      });
      off();

      // Turn 3: follow-up in same ACP session
      let t3Text = "";
      const off3 = acp.onMsg((m) => {
        if (m.method === "session/update" && m.params?.update?.sessionUpdate === "agent_message_chunk") {
          t3Text += m.params?.update?.content?.text || "";
        }
      });
      const t3 = await acp.request("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: "What is the code word? Reply with just the word." }],
      });
      off3();

      saveFixture("acp-cancel.jsonl", acp.log);
      console.log(
        JSON.stringify({
          test: "cancel_acp",
          sessionId,
          t1Stop: t1.result?.stopReason || t1.error,
          cancelledSent: cancelled,
          t2Res: t2.result || t2.error,
          t3Res: t3.result || t3.error,
          t3Text: t3Text.trim(),
        }),
      );
    } finally {
      acp.close();
    }

    // B) CLI --print kill mid-turn + --conversation <id> resume
    const c1 = await runCli("Remember the code word BRAVO9. Reply OK.");
    const c2 = await runCli("Write a 60-word paragraph about rivers.", {
      conversation: c1.conversation,
      killAfterFirstChunk: true,
    });
    const c3 = await runCli("What is the code word? Reply with just the word.", {
      conversation: c1.conversation,
    });
    saveFixture("cli-cancel.json", {
      c1: { code: c1.code, conversation: c1.conversation, text: c1.text },
      c2: {
        code: c2.code,
        signal: c2.signal,
        killed: c2.killed,
        conversation: c2.conversation,
        textPreview: c2.text.slice(0, 80),
      },
      c3: { code: c3.code, conversation: c3.conversation, text: c3.text },
    });
    console.log(
      JSON.stringify({
        test: "cancel_cli",
        c1Ok: c1.code === 0,
        c1Conv: c1.conversation,
        c2Killed: c2.killed,
        c2Code: c2.code,
        c2Signal: c2.signal,
        c3Code: c3.code,
        c3Text: c3.text.trim(),
      }),
    );
  },
};

const which = process.argv[2] || "all";
const list = which === "all" ? ["usage", "acp", "steer", "cancel"] : which.split(",");
for (const k of list) {
  await S[k]();
}
