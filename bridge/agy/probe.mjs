// AGY（官方 agy CLI + 4h）可行性探针。Feasibility probes for the official agy CLI with Gemini 4 Hydrogen.
// 用法 / usage: node bridge/agy/probe.mjs [lean|resume|thinking|rebuild|quota|all]
// usage 来自 stream-json 的 step_update(agent_response, DONE).usage；思考文本来自
// ~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs/transcript_full.jsonl。
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RAW = path.join(HERE, "fixtures", "raw");
fs.mkdirSync(RAW, { recursive: true });
const HOME = os.homedir();
const AGY = process.env.AGY_EXE || path.join(process.env.LOCALAPPDATA, "agy", "bin", "agy.exe");
const MODEL = process.env.PROBE_MODEL || "gemini-4-hydrogen-medium";
const WORK = fs.mkdtempSync(path.join(os.tmpdir(), "agyprobe-"));

// 最小自定义 agent：去掉默认组件，只留一句系统提示。Minimal agent without default components.
const AGENT = "harness-probe";
const agentFile = path.join(HOME, ".gemini", "config", "agents", AGENT, "agent.md");
fs.mkdirSync(path.dirname(agentFile), { recursive: true });
fs.writeFileSync(
  agentFile,
  [
    "---",
    `name: ${AGENT}`,
    "description: harness feasibility probe (auto-generated)",
    "mainAgent: true",
    "excludeDefaultComponents: true",
    "---",
    "You are a terse test assistant. Answer in one short line. Never call tools.",
    "",
  ].join("\n"),
);

let n = 0;
let AGENT_OVERRIDE = null;
function run(label, prompt, { conversation = null, extra = [], model = MODEL } = {}) {
  return new Promise((resolve) => {
    // 长提示超过 Windows 命令行上限（32k 字符）时走 stdin stream-json。Long prompts go through stdin.
    const viaStdin = prompt.length > 20000;
    const args = [
      viaStdin ? "--print" : `--print=${prompt}`,
      "--output-format",
      "stream-json",
      "--agent",
      AGENT_OVERRIDE || AGENT,
      "--dangerously-skip-permissions",
      "--model",
      model,
      ...extra,
    ];
    if (viaStdin) args.push("--input-format", "stream-json");
    if (conversation) args.push("--conversation", conversation);
    const child = spawn(AGY, args, { cwd: WORK, windowsHide: true });
    let buf = "";
    const events = [];
    let err = "";
    child.stdout.on("data", (d) => {
      buf += d;
      let i;
      while ((i = buf.indexOf("\n")) >= 0) {
        const line = buf.slice(0, i).trim();
        buf = buf.slice(i + 1);
        if (line)
          try {
            events.push(JSON.parse(line));
          } catch {
            events.push({ raw: line });
          }
      }
    });
    child.stderr.on("data", (d) => {
      err += d;
    });
    if (viaStdin) child.stdin.end(JSON.stringify({ type: "user", message: { role: "user", content: prompt } }) + "\n");
    else child.stdin.end();
    child.on("close", (code) => {
      fs.writeFileSync(
        path.join(RAW, `${String(++n).padStart(2, "0")}-${label}.jsonl`),
        events.map((e) => JSON.stringify(e)).join("\n"),
      );
      const steps = [];
      let conv = null;
      for (const e of events) {
        conv = conv || e.conversation_id || e.conversationId || e.step_update?.conversation_id || null;
        const s = e.step_update;
        if (s?.step_type === "agent_response" && s.state === "DONE") steps.push({ step: s.step_index, usage: s.usage });
      }
      if (!conv)
        for (const e of events) {
          const m = JSON.stringify(e).match(/"conversation(?:_id|Id)":"([^"]+)"/);
          if (m) {
            conv = m[1];
            break;
          }
        }
      const out = {
        label,
        code,
        conversation: conv,
        steps,
        eventTypes: [...new Set(events.map((e) => e.event || e.type || "raw"))],
        stderr: err.slice(-300),
      };
      console.log(JSON.stringify(out));
      resolve(out);
    });
  });
}

function thoughts(conv) {
  const f = path.join(
    HOME,
    ".gemini",
    "antigravity-cli",
    "brain",
    String(conv),
    ".system_generated",
    "logs",
    "transcript_full.jsonl",
  );
  if (!fs.existsSync(f)) return { file: null };
  const lines = fs.readFileSync(f, "utf8").split("\n").filter(Boolean);
  fs.writeFileSync(path.join(RAW, `transcript-${conv}.jsonl`), lines.join("\n"));
  const keys = new Set();
  let thinkingChars = 0;
  for (const l of lines) {
    try {
      const o = JSON.parse(l);
      Object.keys(o).forEach((k) => keys.add(k));
      const s = JSON.stringify(o);
      const m = s.match(/"(thinking|thought|reasoning)[a-z_]*":"((?:[^"\\]|\\.)*)"/gi);
      if (m) thinkingChars += m.join("").length;
    } catch {}
  }
  return { file: f, lines: lines.length, keys: [...keys], thinkingChars };
}

const filler = (tok, tag) => Array.from({ length: Math.ceil(tok / 1.3) }, (_, i) => `${tag}${i % 97}`).join(" ");
const PUZZLE =
  "Think carefully: how many integers between 1 and 500 are divisible by 3 or 7 but not both? Reply with just the number.";

const S = {
  async lean() {
    await run("lean", "Say OK.");
  },
  async resume() {
    const a = await run("resume-t1", `${filler(3000, "ctx")}\n\nSay OK.`);
    const b = await run("resume-t2", "Say OK again.", { conversation: a.conversation });
    await run("resume-t3", "And once more.", { conversation: b.conversation || a.conversation });
  },
  async thinking() {
    const a = await run("think-t1", PUZZLE, { model: "gemini-4-hydrogen-high" });
    console.log(JSON.stringify({ note: "thoughts after t1", ...thoughts(a.conversation) }));
    await run("think-t2", "Now say OK.", { conversation: a.conversation, model: "gemini-4-hydrogen-high" });
    await run("think-t3", "Say OK again.", { conversation: a.conversation, model: "gemini-4-hydrogen-high" });
    console.log(JSON.stringify({ note: "thoughts after t3", ...thoughts(a.conversation) }));
  },
  // 微窗口重建：新会话注入约 15k 自定义上下文。Rebuild: fresh conversation seeded with ~15k context.
  async rebuild() {
    // stdin stream-json 的事件名未公开（试过 user/user_message/message/prompt 等均被拒），
    // 改为把交接底座写进独立 agent 的系统提示。Seed the handoff via a dedicated agent's system prompt.
    const ag = "harness-probe-handoff";
    const f = path.join(HOME, ".gemini", "config", "agents", ag, "agent.md");
    fs.mkdirSync(path.dirname(f), { recursive: true });
    fs.writeFileSync(
      f,
      [
        "---",
        `name: ${ag}`,
        "description: harness handoff probe (auto-generated)",
        "mainAgent: true",
        "excludeDefaultComponents: true",
        "---",
        "You are a terse test assistant. Answer in one short line. Never call tools.",
        "",
        "# Handoff",
        filler(15000, "hand"),
        "",
      ].join("\n"),
    );
    AGENT_OVERRIDE = ag;
    const a = await run("rebuild-t1", "Acknowledge the handoff with OK.");
    const b = await run("rebuild-t2", "Say OK.", { conversation: a.conversation });
    await run("rebuild-t3", "Say OK again.", { conversation: a.conversation });
    AGENT_OVERRIDE = null;
  },
  async quota() {
    const r = spawnSync(AGY, ["--print=/usage", "--output-format", "json"], {
      encoding: "utf8",
      windowsHide: true,
      timeout: 60000,
    });
    fs.writeFileSync(path.join(RAW, "quota.json"), String(r.stdout));
    console.log(JSON.stringify({ label: "quota", code: r.status, tail: String(r.stdout).slice(-600) }));
  },
};
const which = process.argv[2] || "all";
for (const k of which === "all" ? ["quota", "lean", "resume", "thinking", "rebuild", "quota"] : which.split(",")) {
  console.log(`=== ${k}`);
  await S[k]();
}
