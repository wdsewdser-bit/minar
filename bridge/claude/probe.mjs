// 用法 / usage: node bridge/claude/probe.mjs <lean|thinking|rewind|effort|handoff|gate|all>
// 每次请求的真实 usage 来自 stream-json 的 assistant 事件；原始输出写入 bridge/claude/fixtures/raw/。
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RAW = path.join(HERE, "fixtures", "raw");
const MODEL = process.env.PROBE_MODEL || "haiku";

let WORK = null;
const PLACEHOLDER_EMPTY_MCP = path.join(HERE, "empty-mcp.json");
let EMPTY_MCP = PLACEHOLDER_EMPTY_MCP;

// 延迟初始化临时工作目录，避免被其他模块 import 时产生磁盘副作用
// Lazy-init temp workdir so importing probe.mjs has zero filesystem side effects.
function ensureWorkEnv() {
  fs.mkdirSync(RAW, { recursive: true });
  if (!WORK) {
    WORK = fs.mkdtempSync(path.join(os.tmpdir(), "hprobe-"));
    EMPTY_MCP = path.join(WORK, "empty-mcp.json");
    fs.writeFileSync(EMPTY_MCP, JSON.stringify({ mcpServers: {} }));
  }
  return { WORK, EMPTY_MCP };
}

function cleanupWorkEnv() {
  if (WORK) {
    try {
      fs.rmSync(WORK, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
    WORK = null;
  }
}

// 精简前缀参数 / lean-prefix flags
export const LEAN = [
  "--setting-sources",
  "project",
  "--strict-mcp-config",
  "--mcp-config",
  EMPTY_MCP,
  "--tools",
  "",
  "--disable-slash-commands",
  "--no-chrome",
  "--system-prompt",
  "You are a terse test assistant. Answer in one short line.",
];

// 去掉 CLAUDE.md / 自动记忆 / 附件 / git 提示。Strip memory, attachments, git hints.
export const LEAN_ENV = process.env.PROBE_NO_LEAN_ENV
  ? {}
  : {
      CLAUDE_CODE_DISABLE_CLAUDE_MDS: "1",
      CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
      CLAUDE_CODE_DISABLE_ATTACHMENTS: "1",
      CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: "1",
    };

let seqNo = 0;
export function run(label, prompt, extra = [], { input = null, onEvent = null, timeoutMs = 180000, env = {} } = {}) {
  return new Promise((resolve) => {
    const args = ["-p", "--output-format", "stream-json", "--verbose", "--model", MODEL, ...extra];
    // 长提示超过 Windows 命令行上限时走 stdin。Long prompts go through stdin stream-json.
    const viaStdin = input === null && prompt.length > 20000;
    if (viaStdin) {
      args.push("--input-format", "stream-json");
      input = (c) => c.stdin.end(JSON.stringify({ type: "user", message: { role: "user", content: prompt } }) + "\n");
    } else if (input === null) args.push(prompt);
    const { WORK: workDir, EMPTY_MCP: activeMcp } = ensureWorkEnv();
    const resolvedArgs = args.map((a) =>
      (a === EMPTY_MCP || a === PLACEHOLDER_EMPTY_MCP) && activeMcp ? activeMcp : a,
    );
    const child = spawn(process.env.CLAUDE_EXE || "claude.exe", resolvedArgs, {
      cwd: workDir,
      shell: false,
      windowsHide: true,
      env: { ...process.env, ...LEAN_ENV, ...env },
    });
    let buf = "";
    const events = [];
    let err = "";
    const timer = setTimeout(() => child.kill(), timeoutMs);
    child.stdout.on("data", (d) => {
      buf += d;
      let i;
      while ((i = buf.indexOf("\n")) >= 0) {
        const line = buf.slice(0, i).trim();
        buf = buf.slice(i + 1);
        if (!line) continue;
        try {
          const ev = JSON.parse(line);
          events.push(ev);
          onEvent?.(ev, child);
        } catch {
          /* ignore */
        }
      }
    });
    child.stderr.on("data", (d) => {
      err += d;
    });
    if (input !== null) {
      input(child);
    } else child.stdin.end();
    child.on("close", (code) => {
      clearTimeout(timer);
      const n = String(++seqNo).padStart(2, "0");
      ensureWorkEnv();
      fs.writeFileSync(path.join(RAW, `${n}-${label}.jsonl`), events.map((e) => JSON.stringify(e)).join("\n"));
      resolve(summarize(label, events, code, err));
    });
  });
}

// 按 message.id 去重，取每次 API 请求的 usage。Per-request usage, dedup by message id.
export function summarize(label, events, code, err) {
  const req = new Map();
  let sessionId = null;
  const uuids = [];
  let thinkingChars = 0;
  let result = null;
  for (const e of events) {
    if (e.session_id) sessionId = e.session_id;
    if (e.type === "assistant" && e.message) {
      uuids.push({ uuid: e.uuid, kinds: (e.message.content || []).map((c) => c.type) });
      for (const c of e.message.content || []) if (c.type === "thinking") thinkingChars += (c.thinking || "").length;
      if (e.message.usage) req.set(e.message.id, e.message.usage);
    }
    if (e.type === "result") result = e;
  }
  const usage = [...req.values()].map((u) => ({
    input: u.input_tokens,
    cache_read: u.cache_read_input_tokens,
    cache_write: u.cache_creation_input_tokens,
    cache_write_detail: u.cache_creation,
    output: u.output_tokens,
  }));
  const out = {
    label,
    code,
    sessionId,
    usage,
    thinkingChars,
    assistantUuids: uuids,
    resultText: result?.result?.slice(0, 120),
    resultUsage: result?.usage && {
      input: result.usage.input_tokens,
      cache_read: result.usage.cache_read_input_tokens,
      cache_write: result.usage.cache_creation_input_tokens,
      output: result.usage.output_tokens,
      thinking: result.usage.output_tokens_details?.thinking_tokens,
    },
    isError: result?.is_error,
    stderr: err.slice(-400),
  };
  console.log(JSON.stringify(out));
  return out;
}

// 会话 JSONL 位置 / session transcript location
export function transcriptPath(sessionId) {
  const root = path.join(os.homedir(), ".claude", "projects");
  for (const d of fs.readdirSync(root)) {
    const p = path.join(root, d, `${sessionId}.jsonl`);
    if (fs.existsSync(p)) return p;
  }
  return null;
}
export function transcript(sessionId) {
  const p = transcriptPath(sessionId);
  return p
    ? fs
        .readFileSync(p, "utf8")
        .split("\n")
        .filter(Boolean)
        .map((l) => JSON.parse(l))
    : [];
}

// 约 n 个 token 的填充文本（英文单词约 1.3 token）。Filler of roughly n tokens.
export function filler(n, tag) {
  const words = [];
  for (let i = 0; i < Math.ceil(n / 1.3); i++) words.push(`${tag}${i % 97}`);
  return words.join(" ");
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const THINK = ["--max-thinking-tokens", "4000"];
const PUZZLE =
  "Think carefully step by step internally: how many integers between 1 and 500 are divisible by 3 or 7 but not both? Reply with just the number.";

const scenarios = {
  // 3. 精简前缀 vs 默认前缀 / lean vs default first-turn input
  async lean() {
    await run("lean", "Say OK.", LEAN);
    await run("lean-default-tools", "Say OK.", [
      "--strict-mcp-config",
      "--mcp-config",
      EMPTY_MCP,
      "--setting-sources",
      "project",
    ]);
    await run("lean-default-sysprompt-notools", "Say OK.", [
      "--strict-mcp-config",
      "--mcp-config",
      EMPTY_MCP,
      "--tools",
      "",
      "--setting-sources",
      "project",
    ]);
  },
  // 1. 历史思考是否进入后续请求 / do prior thinking blocks re-enter later requests
  async thinking() {
    const big = filler(3000, "ctx"); // 过缓存最小长度 / exceed min cacheable length
    const t1 = await run("think-t1", `${big}\n\n${PUZZLE}`, [...LEAN, ...THINK]);
    const t2 = await run("think-t2", "Now say OK.", [...LEAN, ...THINK, "--resume", t1.sessionId]);
    const t3 = await run("think-t3", "Say OK again.", [...LEAN, ...THINK, "--resume", t1.sessionId]);
    // 手段 A：剥离 JSONL 中的 thinking 块后 fork 续接 / strip thinking from transcript then resume
    const p = transcriptPath(t1.sessionId);
    const lines = fs
      .readFileSync(p, "utf8")
      .split("\n")
      .filter(Boolean)
      .map((l) => JSON.parse(l));
    let stripped = 0;
    for (const l of lines)
      if (l.message?.content && Array.isArray(l.message.content)) {
        const before = l.message.content.length;
        l.message.content = l.message.content.filter((c) => c.type !== "thinking" && c.type !== "redacted_thinking");
        stripped += before - l.message.content.length;
      }
    const sid2 = crypto.randomUUID();
    const p2 = path.join(path.dirname(p), `${sid2}.jsonl`);
    fs.writeFileSync(p2, lines.map((l) => JSON.stringify({ ...l, sessionId: sid2 })).join("\n") + "\n");
    console.log(JSON.stringify({ note: "stripped thinking blocks", stripped }));
    const s1 = await run("think-stripped-a", "Say OK once more.", [...LEAN, ...THINK, "--resume", sid2]);
    await run("think-stripped-b", "And again.", [...LEAN, ...THINK, "--resume", s1.sessionId]);
    // 手段 B：关闭思考续接 / resume with thinking disabled
    await run("think-off-resume", "Final OK.", [...LEAN, "--max-thinking-tokens", "0", "--resume", t1.sessionId]);
  },
  // 1b. 大量思考后下一轮的缓存写入量，判断历史思考是否重新计入 / heavy thinking: is it re-sent next turn?
  async thinking2() {
    const big = filler(3000, "ctx");
    const HARD =
      "Think very carefully and at length, checking every case twice: count the integers n in [1, 3000] such that n is divisible by exactly two of {3, 5, 7, 11}. Reply with just the number.";
    const t1 = await run("think2-t1", `${big}\n\n${HARD}`, [
      ...LEAN,
      "--max-thinking-tokens",
      "16000",
      "--effort",
      "high",
    ]);
    const t2 = await run("think2-t2-same", "Now say OK.", [
      ...LEAN,
      "--max-thinking-tokens",
      "16000",
      "--effort",
      "high",
      "--resume",
      t1.sessionId,
    ]);
    const t3 = await run("think2-t3-effort-low", "Say OK.", [...LEAN, "--effort", "low", "--resume", t2.sessionId]);
    const t4 = await run("think2-t4-thinking-off", "Say OK.", [
      ...LEAN,
      "--max-thinking-tokens",
      "0",
      "--resume",
      t3.sessionId,
    ]);
    await run("think2-t5-back-high", "Say OK.", [
      ...LEAN,
      "--max-thinking-tokens",
      "16000",
      "--effort",
      "high",
      "--resume",
      t4.sessionId,
    ]);
  },
  // 2. resume-session-at 闪回 / rewind to an earlier assistant message
  async rewind() {
    const base = filler(3000, "base");
    const t1 = await run("rw-t1", `${base}\n\nRemember the code word APPLE. Say OK.`, LEAN);
    const anchor = t1.assistantUuids.at(-1).uuid;
    const t2 = await run("rw-t2-junk", `${filler(6000, "junk")}\n\nSay OK.`, [...LEAN, "--resume", t1.sessionId]);
    await run("rw-t3-normal", "Say OK.", [...LEAN, "--resume", t2.sessionId]);
    const r1 = await run("rw-rewound", "What was the code word? Did I send you any junk words after it? One line.", [
      ...LEAN,
      "--resume",
      t1.sessionId,
      "--resume-session-at",
      anchor,
    ]);
    await run("rw-after-rewind", "Say OK.", [...LEAN, "--resume", r1.sessionId]);
    const tr = transcript(r1.sessionId);
    console.log(
      JSON.stringify({
        note: "transcript after rewind",
        entries: tr.length,
        junkStillInFile: tr.some((l) => JSON.stringify(l).includes("junk5 ")),
      }),
    );
  },
  // 4. 中途切思考强度 / switch thinking level mid-session
  async effort() {
    const base = filler(3000, "eff");
    const t1 = await run("eff-t1-think4k", `${base}\n\nSay OK.`, [...LEAN, ...THINK]);
    const t2 = await run("eff-t2-same", "Say OK.", [...LEAN, ...THINK, "--resume", t1.sessionId]);
    const t3 = await run("eff-t3-think16k", "Say OK.", [
      ...LEAN,
      "--max-thinking-tokens",
      "16000",
      "--resume",
      t2.sessionId,
    ]);
    const t4 = await run("eff-t4-think0", "Say OK.", [...LEAN, "--max-thinking-tokens", "0", "--resume", t3.sessionId]);
    await run("eff-t5-effort-low", "Say OK.", [...LEAN, "--effort", "low", "--resume", t4.sessionId]);
  },
  // 5. 换窗：15k 交接底座 / fresh window with a ~15k handoff base
  async handoff() {
    const handoffBase = `# Handoff\n${filler(15000, "hand")}`;
    const h1 = await run("ho-t1", `${handoffBase}\n\nAcknowledge with OK.`, LEAN);
    await run("ho-t2", "Say OK.", [...LEAN, "--resume", h1.sessionId]);
    fs.writeFileSync(path.join(RAW, "ttl-session.txt"), h1.sessionId);
  },
  // 5b. 缓存有效期：闲置 6 分钟与 61 分钟后再读 / TTL check after 6 min idle
  async ttl() {
    const sid = fs.readFileSync(path.join(RAW, "ttl-session.txt"), "utf8").trim();
    const waitMin = Number(process.env.TTL_WAIT_MIN || 6);
    await sleep(waitMin * 60000);
    await run(`ttl-after-${waitMin}m`, "Say OK.", [...LEAN, "--resume", sid]);
  },
  // 6. Gate：工具挂起时取消与插话 / interrupt & steer while a tool call is pending
  async gate() {
    const { WORK: workDir } = ensureWorkEnv();
    const mcp = path.join(workDir, "gate-mcp.json");
    fs.writeFileSync(
      mcp,
      JSON.stringify({ mcpServers: { gate: { command: "node", args: [path.join(HERE, "gate-mcp.mjs")] } } }),
    );
    const flags = [
      "--setting-sources",
      "project",
      "--strict-mcp-config",
      "--mcp-config",
      mcp,
      "--tools",
      "",
      "--disable-slash-commands",
      "--no-chrome",
      "--allowedTools",
      "mcp__gate__wait_gate",
      "--system-prompt",
      "You are a test assistant. Use tools when asked.",
      "--input-format",
      "stream-json",
    ];
    const user = (text) => JSON.stringify({ type: "user", message: { role: "user", content: text } }) + "\n";
    // 6a 插话：工具挂起时追加一条用户消息 / steer: send a user message while tool pending
    const t0 = Date.now();
    const timeline = [];
    await run("gate-steer", null, flags, {
      timeoutMs: 120000,
      input: (c) => c.stdin.write(user("Call the wait_gate tool with seconds=20, then tell me what it returned.")),
      onEvent: (ev, c) => {
        timeline.push({
          t: Date.now() - t0,
          type: ev.type,
          sub: ev.subtype,
          kinds: ev.message?.content?.map?.((x) => x.type),
        });
        if (ev.type === "assistant" && ev.message.content.some((x) => x.type === "tool_use") && !c._steered) {
          c._steered = true;
          setTimeout(() => c.stdin.write(user("STEER: also add the word BANANA to your final answer.")), 3000);
        }
        if (ev.type === "result") c.stdin.end();
      },
    });
    console.log(JSON.stringify({ note: "gate-steer timeline", timeline }));
    // 6b 取消：工具挂起时发 interrupt 控制请求 / cancel: interrupt control request while pending
    const t1 = Date.now();
    const tl2 = [];
    await run("gate-interrupt", null, flags, {
      timeoutMs: 120000,
      input: (c) => c.stdin.write(user("Call the wait_gate tool with seconds=60, then tell me what it returned.")),
      onEvent: (ev, c) => {
        tl2.push({
          t: Date.now() - t1,
          type: ev.type,
          sub: ev.subtype,
          kinds: ev.message?.content?.map?.((x) => x.type),
        });
        if (ev.type === "assistant" && ev.message.content.some((x) => x.type === "tool_use") && !c._int) {
          c._int = true;
          setTimeout(
            () =>
              c.stdin.write(
                JSON.stringify({ type: "control_request", request_id: "int-1", request: { subtype: "interrupt" } }) +
                  "\n",
              ),
            3000,
          );
        }
        if (ev.type === "result") c.stdin.end();
      },
    });
    console.log(JSON.stringify({ note: "gate-interrupt timeline", timeline: tl2 }));
  },
};

// 尾部剥离：只删“最后一个真实用户输入之后”的助手 thinking 块，原地改写同一会话文件。
// Tail strip: remove thinking only from assistant entries after the last real user prompt, in place.
export function stripTail(sessionId) {
  const p = transcriptPath(sessionId);
  const lines = fs
    .readFileSync(p, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((l) => JSON.parse(l));
  const isRealUser = (e) =>
    e.type === "user" &&
    e.message &&
    (typeof e.message.content === "string" ||
      (Array.isArray(e.message.content) && e.message.content.some((c) => c.type === "text")));
  let start = -1;
  lines.forEach((e, i) => {
    if (isRealUser(e)) start = i;
  });
  let blocks = 0;
  const dropped = new Map();
  const out = [];
  lines.forEach((e, i) => {
    if (i > start && e.type === "assistant" && Array.isArray(e.message?.content)) {
      const before = e.message.content.length;
      e.message.content = e.message.content.filter((c) => c.type !== "thinking" && c.type !== "redacted_thinking");
      blocks += before - e.message.content.length;
      if (e.message.content.length === 0) {
        dropped.set(e.uuid, e.parentUuid);
        return;
      }
    }
    out.push(e);
  });
  // 被删条目的子节点改挂到其父节点 / relink children of dropped entries
  const resolve = (u) => {
    while (u && dropped.has(u)) u = dropped.get(u);
    return u;
  };
  for (const e of out) if (e.parentUuid && dropped.has(e.parentUuid)) e.parentUuid = resolve(e.parentUuid);
  fs.writeFileSync(p, out.map((e) => JSON.stringify(e)).join("\n") + "\n");
  return { blocks, droppedEntries: dropped.size };
}

const PUZZLES = [
  "Count integers n in [1, 2000] divisible by exactly two of {3, 5, 7, 11}. Think carefully, check twice. Reply with just the number.",
  "How many 4-digit numbers have digits summing to 17 with no digit repeated? Think carefully, check twice. Reply with just the number.",
  "Number of lattice paths from (0,0) to (7,7) with unit right/up steps that never go above the diagonal y=x+1. Think carefully. Reply with just the number.",
  "How many subsets of {1..15} have sum divisible by 5? Think carefully. Reply with just the number.",
  "Find the number of integer solutions (a,b,c) with 0<=a,b,c<=9 and a+2b+3c=20. Think carefully. Reply with just the number.",
];
const TH = ["--max-thinking-tokens", "8000", "--effort", "high"];
const think = (r) => (r.resultUsage ? r : r);

Object.assign(scenarios, {
  // 3.1 连续 5 轮带思考：剥离组 vs 对照组 / 5 thinking turns, strip vs control
  async tailstrip() {
    for (const mode of ["control", "strip"]) {
      const base = filler(3000, "ts");
      let sid = null;
      const rows = [];
      for (let i = 0; i < PUZZLES.length; i++) {
        const prompt = i === 0 ? `${base}\n\n${PUZZLES[0]}` : PUZZLES[i];
        const r = await run(`ts-${mode}-t${i + 1}`, prompt, [...LEAN, ...TH, ...(sid ? ["--resume", sid] : [])]);
        sid = r.sessionId;
        const st = mode === "strip" ? stripTail(sid) : null;
        rows.push({
          turn: i + 1,
          sid: sid.slice(0, 8),
          usage: r.usage.map((u) => [u.input, u.cache_read, u.cache_write]),
          out: r.resultUsage?.output,
          answer: r.resultText,
          strip: st,
        });
      }
      // 剥离后闪回到第 2 轮检查点 / rewind to turn-2 checkpoint after strips
      if (mode === "strip") {
        const tr = transcript(sid).filter((e) => e.type === "assistant");
        const anchors = tr.filter((e) => e.message.content.some((c) => c.type === "text"));
        const anchor = anchors[1]?.uuid;
        const rw = await run("ts-strip-rewind-to-t2", "What was your answer to the second question? One line.", [
          ...LEAN,
          ...TH,
          "--resume",
          sid,
          "--resume-session-at",
          anchor,
        ]);
        rows.push({
          rewind: true,
          usage: rw.usage.map((u) => [u.input, u.cache_read, u.cache_write]),
          answer: rw.resultText,
          code: rw.code,
          err: rw.stderr,
        });
      }
      console.log(JSON.stringify({ note: `tailstrip-${mode}`, rows }));
    }
  },
  // 3.2 含工具调用的回合 / turn with think → tool → think
  async tailstriptool() {
    const { WORK: workDir2 } = ensureWorkEnv();
    const mcp = path.join(workDir2, "gate-mcp.json");
    fs.writeFileSync(
      mcp,
      JSON.stringify({ mcpServers: { gate: { command: "node", args: [path.join(HERE, "gate-mcp.mjs")] } } }),
    );
    const flags = [
      "--setting-sources",
      "project",
      "--strict-mcp-config",
      "--mcp-config",
      mcp,
      "--tools",
      "",
      "--disable-slash-commands",
      "--no-chrome",
      "--allowedTools",
      "mcp__gate__wait_gate",
      ...TH,
      "--system-prompt",
      "You are a test assistant. Use tools when asked.",
    ];
    const base = filler(3000, "tt");
    const t1 = await run(
      "tt-t1-tool",
      `${base}\n\nFirst think about which of 17, 21, 23 are prime. Then call wait_gate with seconds=1. After it returns, think again and reply with the primes and the tool output.`,
      flags,
    );
    const kinds = transcript(t1.sessionId)
      .filter((e) => e.type === "assistant")
      .map((e) => e.message.content.map((c) => c.type).join("+"));
    const st = stripTail(t1.sessionId);
    const t2 = await run("tt-t2-after-strip", PUZZLES[1], [...flags, "--resume", t1.sessionId]);
    stripTail(t2.sessionId);
    const t3 = await run("tt-t3", "Say OK.", [...flags, "--resume", t2.sessionId]);
    console.log(
      JSON.stringify({
        note: "tailstrip-tool",
        kindsBeforeStrip: kinds,
        strip: st,
        t1: t1.usage.map((u) => [u.input, u.cache_read, u.cache_write]),
        t1out: t1.resultUsage?.output,
        t2: t2.usage.map((u) => [u.input, u.cache_read, u.cache_write]),
        t2code: t2.code,
        t2err: t2.stderr,
        t2ans: t2.resultText,
        t3: t3.usage.map((u) => [u.input, u.cache_read, u.cache_write]),
        t3code: t3.code,
      }),
    );
  },
});

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
if (isMain) {
  const which = process.argv[2] || "all";
  const order = which === "all" ? ["lean", "thinking", "rewind", "effort", "handoff", "gate"] : which.split(",");
  ensureWorkEnv();
  try {
    for (const k of order) {
      console.log(`=== ${k}`);
      await scenarios[k]();
    }
  } finally {
    cleanupWorkEnv();
  }
}
