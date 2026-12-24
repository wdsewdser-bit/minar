#!/usr/bin/env node
// AGY -p 单次模式 vs 后台常驻交互模式首字延迟对比探针
// Usage: node bridge/agy/probe-resident.mjs [--runs 3] [--model gemini-4-hydrogen-low]

import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PTY_SCRIPT = path.join(HERE, "agy-pty.py");
const HOME = os.homedir();
const AGY =
  process.env.HARNESS_AGY_BIN ||
  process.env.AGY_EXE ||
  path.join(process.env.LOCALAPPDATA || "", "agy", "bin", "agy.exe");
const PYTHON = process.env.HARNESS_PYTHON_BIN || "python";

const argv = process.argv.slice(2);
const argVal = (flag, fallback) => {
  const i = argv.indexOf(flag);
  return i >= 0 && i + 1 < argv.length ? argv[i + 1] : fallback;
};
const RUNS = Math.max(1, Number(argVal("--runs", "3")) || 3);
const MODEL = argVal("--model", process.env.PROBE_MODEL || "gemini-4-hydrogen-low");
const OUT_REPORT = argVal("--out", "");

const AGENT_NAME = `harness-lat-probe-${process.pid}`;
const AGENT_DIR = path.join(HOME, ".gemini", "config", "agents", AGENT_NAME);
const BRAIN_ROOT = path.join(HOME, ".gemini", "antigravity-cli", "brain");
const SETTINGS_FILE = path.join(HOME, ".gemini", "antigravity-cli", "settings.json");
const SETTINGS_JSON = JSON.stringify({ permissions: { allow: [] } });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function ensureTrustedWorkspace(cwd) {
  const norm = path.resolve(cwd);
  let cfg = {};
  try {
    const raw = fs.readFileSync(SETTINGS_FILE, "utf8");
    if (raw.trim()) cfg = JSON.parse(raw);
  } catch {}
  if (!cfg || typeof cfg !== "object" || Array.isArray(cfg)) cfg = {};
  const list = Array.isArray(cfg.trustedWorkspaces) ? cfg.trustedWorkspaces : [];
  if (!list.some((p) => String(p).toLowerCase() === norm.toLowerCase())) {
    cfg.trustedWorkspaces = [...list, norm];
    fs.mkdirSync(path.dirname(SETTINGS_FILE), { recursive: true });
    const tmp = `${SETTINGS_FILE}.tmp.${process.pid}`;
    fs.writeFileSync(tmp, JSON.stringify(cfg, null, 2) + "\n");
    fs.renameSync(tmp, SETTINGS_FILE);
  }
}

function readTranscriptSteps(convId) {
  if (!convId) return [];
  const file = path.join(BRAIN_ROOT, convId, ".system_generated", "logs", "transcript_full.jsonl");
  try {
    return fs
      .readFileSync(file, "utf8")
      .split("\n")
      .filter((l) => l.trim() !== "")
      .map((l) => {
        try {
          return JSON.parse(l);
        } catch {
          return null;
        }
      })
      .filter(Boolean);
  } catch {
    return [];
  }
}

function matchNewConversation(knownDirs, promptNeedle) {
  const needle = String(promptNeedle).trim().slice(0, 200);
  let entries = [];
  try {
    entries = fs.readdirSync(BRAIN_ROOT, { withFileTypes: true });
  } catch {
    return null;
  }
  for (const d of entries) {
    if (!d.isDirectory() || knownDirs.has(d.name)) continue;
    const steps = readTranscriptSteps(d.name);
    const user = steps.find((s) => s.type === "USER_INPUT");
    if (user && typeof user.content === "string" && user.content.includes(needle)) {
      return d.name;
    }
  }
  return null;
}

function runPrintTurn(cwd, prompt, conversationId = null) {
  return new Promise((resolve, reject) => {
    const args = [
      "--print=",
      "--input-format",
      "stream-json",
      "--output-format",
      "stream-json",
      "--model",
      MODEL,
      "--agent",
      AGENT_NAME,
    ];
    if (conversationId) args.push("--conversation", conversationId);
    args.push("--settings", SETTINGS_JSON);

    const t0 = performance.now();
    const child = spawn(AGY, args, { cwd, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
    child.stdin.write(JSON.stringify({ event: "user", message: { content: prompt } }) + "\n");
    child.stdin.end();

    let buf = "";
    let stderr = "";
    let firstTextMs = null;
    let initMs = null;
    let convId = conversationId;
    let text = "";
    let usage = null;

    const onLine = (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let o;
      try {
        o = JSON.parse(trimmed);
      } catch {
        return;
      }
      if (o.event === "init") {
        if (initMs === null) initMs = performance.now() - t0;
        if (o.conversation_id) convId = o.conversation_id;
      } else if (o.event === "step_update") {
        const su = o.step_update || {};
        if (su.conversation_id) convId = su.conversation_id;
        if (su.step_type === "agent_response" && typeof su.text_delta === "string" && su.text_delta.length > 0) {
          if (firstTextMs === null) firstTextMs = performance.now() - t0;
          text += su.text_delta;
        }
      } else if (o.event === "result") {
        const res = o.result || {};
        if (res.conversation_id) convId = res.conversation_id;
        if (firstTextMs === null && typeof res.response === "string" && res.response.length > 0) {
          firstTextMs = performance.now() - t0;
          text = res.response;
        }
        usage = res.usage || null;
      }
    };

    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (d) => {
      buf += d;
      let idx;
      while ((idx = buf.indexOf("\n")) >= 0) {
        onLine(buf.slice(0, idx));
        buf = buf.slice(idx + 1);
      }
    });
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (d) => {
      stderr += d;
    });
    child.on("error", reject);
    child.on("close", (code) => {
      if (buf.trim()) onLine(buf);
      const totalMs = performance.now() - t0;
      if (code !== 0 || firstTextMs === null) {
        reject(new Error(`-p turn failed (code=${code}): ${stderr.slice(-400)}`));
        return;
      }
      resolve({
        convId,
        initMs: Math.round(initMs ?? firstTextMs),
        firstTextMs: Math.round(firstTextMs),
        totalMs: Math.round(totalMs),
        text: text.trim(),
        usage,
      });
    });
  });
}

async function runResidentSession(cwd, warmupPrompt, followupPrompts) {
  ensureTrustedWorkspace(cwd);
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy-res-lat-"));
  const logFile = path.join(tmp, "cli.log");
  const knownDirs = new Set();
  try {
    for (const d of fs.readdirSync(BRAIN_ROOT, { withFileTypes: true })) {
      if (d.isDirectory()) knownDirs.add(d.name);
    }
  } catch {}

  const args = [
    "-I",
    PTY_SCRIPT,
    "--cwd",
    cwd,
    "--",
    AGY,
    "--model",
    MODEL,
    "--agent",
    AGENT_NAME,
    "--settings",
    SETTINGS_JSON,
    "--log-file",
    logFile,
    "-i",
    warmupPrompt,
  ];

  const tCold0 = performance.now();
  const child = spawn(PYTHON, args, { cwd, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
  let ptyExited = false;
  child.on("close", () => {
    ptyExited = true;
  });

  const waitTurnFromTranscript = async (convIdRef, startLine, promptNeedle, tStart) => {
    const deadline = Date.now() + 45000;
    while (Date.now() < deadline) {
      if (!convIdRef.id) {
        const found = matchNewConversation(knownDirs, promptNeedle);
        if (found) convIdRef.id = found;
      }
      if (convIdRef.id) {
        const steps = readTranscriptSteps(convIdRef.id).slice(startLine);
        const userIdx = steps.findIndex((s) => s.type === "USER_INPUT");
        if (userIdx >= 0) {
          const modelSteps = steps.slice(userIdx + 1);
          const doneResp = modelSteps.find(
            (s) =>
              s.source === "MODEL" &&
              s.type === "PLANNER_RESPONSE" &&
              s.status === "DONE" &&
              (!s.tool_calls || s.tool_calls.length === 0),
          );
          if (doneResp) {
            const firstTextMs = Math.round(performance.now() - tStart);
            return {
              firstTextMs,
              text: String(doneResp.content ?? "").trim(),
              usage: {
                input_tokens: doneResp.input_tokens ?? 0,
                cache_read_tokens: doneResp.cache_read_tokens ?? 0,
                output_tokens: doneResp.output_tokens ?? 0,
              },
            };
          }
        }
      }
      if (ptyExited) throw new Error("Resident PTY exited unexpectedly");
      await sleep(15);
    }
    throw new Error("Resident turn timed out waiting for transcript_full.jsonl");
  };

  try {
    const convRef = { id: null };
    const cold = await waitTurnFromTranscript(convRef, 0, warmupPrompt, tCold0);
    // Wait quiet window so TUI input loop is completely idle before follow-up turn
    await sleep(1600);

    const followups = [];
    for (const p of followupPrompts) {
      const startLine = readTranscriptSteps(convRef.id).length;
      const t0 = performance.now();
      child.stdin.write(JSON.stringify({ type: "input", text: p, paste: true }) + "\n");
      const res = await waitTurnFromTranscript(convRef, startLine, p, t0);
      followups.push({ prompt: p, ...res });
      await sleep(1600);
    }
    return { convId: convRef.id, cold, followups };
  } finally {
    try {
      child.stdin.write(JSON.stringify({ type: "kill" }) + "\n");
    } catch {}
    await new Promise((resolve) => {
      if (ptyExited) return resolve();
      const timer = setTimeout(() => {
        try {
          child.kill();
        } catch {}
        resolve();
      }, 1500);
      child.once("close", () => {
        clearTimeout(timer);
        resolve();
      });
    });
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

function stats(arr) {
  const sorted = [...arr].sort((a, b) => a - b);
  const mean = Math.round(arr.reduce((s, x) => s + x, 0) / arr.length);
  const median = sorted[Math.floor(sorted.length / 2)];
  return { min: sorted[0], median, mean, max: sorted[sorted.length - 1] };
}

async function main() {
  const workDir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-probe-cwd-"));
  fs.mkdirSync(AGENT_DIR, { recursive: true });
  fs.writeFileSync(
    path.join(AGENT_DIR, "agent.md"),
    [
      "---",
      `name: ${AGENT_NAME}`,
      "description: minimal latency probe agent (auto-cleaned)",
      "mainAgent: true",
      "excludeDefaultComponents: true",
      "---",
      "Reply with the single requested token only. Never call tools.",
      "",
    ].join("\n"),
    "utf8",
  );

  try {
    console.log(`[probe] model=${MODEL}, runs=${RUNS}`);

    // 1. Measure -p mode first-token latency (3 runs: 1 new + 2 resumed, plus standalone -p runs)
    const printRuns = [];
    let printConv = null;
    for (let i = 1; i <= RUNS; i++) {
      const prompt = `Reply ${i}`;
      const r = await runPrintTurn(workDir, prompt, printConv);
      printConv = r.convId;
      printRuns.push({ run: i, prompt, ...r });
      console.log(
        `[-p #${i}] firstText=${r.firstTextMs}ms (init=${r.initMs}ms, total=${r.totalMs}ms) text=${JSON.stringify(r.text)}`,
      );
    }

    // 2. Measure resident mode: 3 independent 2-message resident sessions OR 1 resident session with 1 warmup + RUNS follow-up turns.
    // Run 1 resident session sending initial message + RUNS follow-up messages (Turn 2..Turn N+1):
    const followupPrompts = Array.from({ length: RUNS }, (_, i) => `Reply ${i + 1}`);
    const resident = await runResidentSession(workDir, "Reply 0", followupPrompts);
    console.log(
      `[resident warmup #-i] firstText=${resident.cold.firstTextMs}ms text=${JSON.stringify(resident.cold.text)}`,
    );
    resident.followups.forEach((f, idx) => {
      console.log(
        `[resident follow-up #${idx + 1} (turn ${idx + 2})] firstText=${f.firstTextMs}ms text=${JSON.stringify(f.text)}`,
      );
    });

    const pLat = printRuns.map((r) => r.firstTextMs);
    const rLat = resident.followups.map((r) => r.firstTextMs);
    const pStat = stats(pLat);
    const rStat = stats(rLat);
    const savedMedianMs = pStat.median - rStat.median;
    const savedPct = ((savedMedianMs / pStat.median) * 100).toFixed(1);
    const speedup = (pStat.median / Math.max(1, rStat.median)).toFixed(2);

    const summary = {
      measuredAt: new Date().toISOString(),
      model: MODEL,
      runs: RUNS,
      printMode: { runs: printRuns, statsMs: pStat },
      residentMode: {
        convId: resident.convId,
        coldStartTurn1Ms: resident.cold.firstTextMs,
        followups: resident.followups,
        statsMs: rStat,
      },
      comparison: { savedMedianMs, savedPct: `${savedPct}%`, speedup: `${speedup}x` },
    };
    console.log("\n=== SUMMARY ===");
    console.log(JSON.stringify(summary, null, 2));

    if (OUT_REPORT) {
      fs.mkdirSync(path.dirname(OUT_REPORT), { recursive: true });
      fs.writeFileSync(OUT_REPORT, JSON.stringify(summary, null, 2) + "\n");
    }
  } finally {
    try {
      const cfg = JSON.parse(fs.readFileSync(SETTINGS_FILE, "utf8"));
      if (Array.isArray(cfg.trustedWorkspaces)) {
        const norm = path.resolve(workDir).toLowerCase();
        cfg.trustedWorkspaces = cfg.trustedWorkspaces.filter((p) => String(p).toLowerCase() !== norm);
        fs.writeFileSync(SETTINGS_FILE, JSON.stringify(cfg, null, 2) + "\n");
      }
    } catch {}
    fs.rmSync(AGENT_DIR, { recursive: true, force: true });
    fs.rmSync(workDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
