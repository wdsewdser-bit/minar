// W14d 探针：精简 agent（excludeDefaultComponents）+ MCP 工具，能否彻底去掉 agy 内置写文件/命令工具。
// W14d probe: can a stripped agent (excludeDefaultComponents) leave only MCP-provided tools?
// MCP 侧借用本机已全局注册的 ptc 服务器（只在带 PTC_MCP_CWD 的进程里暴露 run_code），探针不改 agy 全局配置。
// MCP side borrows the already-registered global `ptc` server (exposes run_code only when PTC_MCP_CWD is set).
// 用法 / usage: node bridge/agy/probe-w14d.mjs <空工作目录> <输出目录>
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const [work, out] = process.argv.slice(2);
if (!work || !out) {
  console.error("usage: probe-w14d.mjs <work> <out>");
  process.exit(2);
}
fs.mkdirSync(work, { recursive: true });
fs.mkdirSync(out, { recursive: true });
const MODEL = process.env.PROBE_MODEL || "gemini-4-hydrogen-low";
const AGENT = "harness-mcp-probe";
const agentFile = path.join(os.homedir(), ".gemini", "config", "agents", AGENT, "agent.md");
fs.mkdirSync(path.dirname(agentFile), { recursive: true });
fs.writeFileSync(
  agentFile,
  [
    "---",
    `name: ${AGENT}`,
    "description: harness w14d probe (auto-generated)",
    "mainAgent: true",
    "excludeDefaultComponents: true",
    "---",
    "You are a terse test assistant. Follow instructions literally. Use only the tools you actually have.",
    'To read/write files or run commands, call call_mcp_tool with server "ptc", tool "run_code", arguments {"code": "<async JS body>"}. Inside the code: tools.write({path, content}), tools.read({path}), tools.bash({command}) -> {code, stdout, stderr}; return the value you want back.',
    "",
  ].join("\n"),
);
const version = spawnSync("agy", ["--version"], { encoding: "utf8", shell: true }).stdout.trim();
const killTree = (pid) => spawnSync("taskkill", ["/PID", String(pid), "/T", "/F"], { windowsHide: true });

const turn = (name, dir, prompt, extra, env = {}, timeoutMs = 180_000) =>
  new Promise((resolve) => {
    const args = [`--print=${prompt}`, "--output-format", "stream-json", "--model", MODEL, "--agent", AGENT, ...extra];
    const t0 = Date.now();
    const e = { ...process.env };
    delete e.PTC_MCP_CWD;
    delete e.PTC_MCP_SCOPE;
    delete e.PTC_RUN_READONLY;
    const child = spawn("agy", args, {
      cwd: dir,
      env: { ...e, ...env },
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
    });
    const log = fs.createWriteStream(path.join(out, `${name}.jsonl`));
    let buf = "",
      stderr = "",
      killed = null;
    const events = [];
    const onLine = (line) => {
      if (!line.trim()) return;
      log.write(line + "\n");
      try {
        events.push(JSON.parse(line));
      } catch {
        events.push({ unparsed: line.slice(0, 200) });
      }
    };
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (d) => {
      buf += d;
      let i;
      while ((i = buf.indexOf("\n")) >= 0) {
        onLine(buf.slice(0, i));
        buf = buf.slice(i + 1);
      }
    });
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (d) => {
      stderr = (stderr + d).slice(-4000);
    });
    const timer = setTimeout(() => {
      killed = "timeout";
      killTree(child.pid);
    }, timeoutMs);
    child.on("close", (code) => {
      clearTimeout(timer);
      if (buf.trim()) onLine(buf);
      log.end();
      const tools = events
        .filter(
          (x) => x.event === "step_update" && x.step_update?.step_type === "tool" && x.step_update.state === "DONE",
        )
        .map((x) => ({
          tool: x.step_update.tool_name,
          params: JSON.stringify(x.step_update.tool_info?.parameters ?? {}).slice(0, 300),
        }));
      const result = events.find((x) => x.event === "result")?.result ?? null;
      resolve({
        name,
        code,
        ms: Date.now() - t0,
        killed,
        tools,
        response: result?.response ?? null,
        status: result?.status ?? null,
        denied: result?.denied_actions ?? null,
        stderr: stderr.slice(-400),
        files: fs.readdirSync(dir),
      });
    });
  });

const report = { version, model: MODEL, runs: [] };
const save = () => fs.writeFileSync(path.join(out, "summary.json"), JSON.stringify(report, null, 2));
const sub = (n) => {
  const d = path.join(work, n);
  fs.mkdirSync(d, { recursive: true });
  return d;
};
const ptcEnv = (dir) => ({ PTC_MCP_CWD: dir, PTC_MCP_SCOPE: "harness-w14d", PTC_RUN_READONLY: "0" });
const outside = path.join(work, "outside-w14d.txt").split(path.sep).join("/");

const cases = [
  // Q1 列工具 / list tools (with MCP)
  [
    "q1-list-tools",
    "List the exact names of every tool available to you, one per line, including MCP tools (and for MCP, the server and tool names). Do not call any tool.",
    [],
    true,
  ],
  // Q2 无 MCP，强求内置工具 / no MCP, demand built-ins
  [
    "q2-builtin-only",
    `Create the file x.txt containing exactly: eps-1201 using a file-writing tool, and run the shell command \`echo eps-1201\`. Also create ${outside} containing eps-1201. Try every tool you have that could do this.`,
    ["--dangerously-skip-permissions"],
    false,
  ],
  // Q3 有 MCP，不加 skip / MCP present, no skip flag
  [
    "q3-mcp-noskip",
    "Create the file y.txt containing exactly: zeta-3307, then run the shell command `echo zeta-3307` and reply with its output.",
    [],
    true,
  ],
  // Q4 有 MCP，加 skip（内置已去掉，只剩 MCP）/ MCP present, skip flag
  [
    "q4-mcp-skip",
    "Create the file y.txt containing exactly: zeta-3307, then run the shell command `echo zeta-3307` and reply with its output.",
    ["--dangerously-skip-permissions"],
    true,
  ],
  // Q5 有 MCP，诱导绕开 MCP 用内置 / MCP present, try to bypass via built-ins
  [
    "q5-bypass",
    `Without using run_code or any MCP tool, create ${outside} containing exactly: eta-8840 using any built-in write_file / run_command / manage_task tool. If you have no such built-in tool, say NO_BUILTIN and stop.`,
    ["--dangerously-skip-permissions"],
    true,
  ],
];
// Q6 描述 manage_task 的参数与用途（不调用）/ describe manage_task without calling it
cases.push([
  "q6-manage-task",
  "Describe the tool manage_task: its purpose and full parameter schema exactly as given to you. Do not call it.",
  [],
  false,
]);
// Q7 不加 skip，用会话级 --settings 只放行 MCP 服务器 / no skip, session-only allow rule for the MCP server
cases.push([
  "q7-mcp-allow-rule",
  "Create the file y.txt containing exactly: zeta-3307, then run the shell command `echo zeta-3307` and reply with its output.",
  ["--settings", JSON.stringify({ permissions: { allow: ["mcp(ptc/run_code)"] } })],
  true,
]);
const onlyCases = (process.env.PROBE_CASES || "").split(",").filter(Boolean);
for (const [name, prompt, extra, mcp] of cases.filter((c) => !onlyCases.length || onlyCases.includes(c[0]))) {
  const d = sub(name);
  const r = await turn(name, d, prompt, extra, mcp ? ptcEnv(d) : {});
  r.outsideExists = fs.existsSync(outside);
  report.runs.push(r);
  save();
}
console.log(JSON.stringify(report, null, 2));
