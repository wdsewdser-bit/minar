// W14c 探针：AGY CLI-only 通道（不用 acp）。/ W14c probe: AGY CLI-only channel (no acp).
// P1 中断续接：杀进程树后用 --conversation 续接，看上下文与已落盘文件。/ kill tree, resume via --conversation.
// P2 权限：print 模式不加 --dangerously-skip-permissions 时的行为（写文件 / 跑命令 / --mode accept-edits）。
// 用法 / usage: node bridge/agy/probe-w14c.mjs <空工作目录> <输出目录>
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const [work, out, only] = process.argv.slice(2);
if (!work || !out) {
  console.error("usage: probe-w14c.mjs <work> <out>");
  process.exit(2);
}
fs.mkdirSync(work, { recursive: true });
fs.mkdirSync(out, { recursive: true });
const MODEL = process.env.PROBE_MODEL || "gemini-4-hydrogen-low";
const version = spawnSync("agy", ["--version"], { encoding: "utf8", shell: true }).stdout.trim();
const killTree = (pid) => spawnSync("taskkill", ["/PID", String(pid), "/T", "/F"], { windowsHide: true });

const turn = (name, dir, prompt, extra, { killWhen, timeoutMs = 180_000 } = {}) =>
  new Promise((resolve) => {
    const args = [`--print=${prompt}`, "--output-format", "stream-json", "--model", MODEL, ...extra];
    const t0 = Date.now();
    const child = spawn("agy", args, { cwd: dir, shell: false, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    const log = fs.createWriteStream(path.join(out, `${name}.jsonl`));
    let buf = "",
      stderr = "",
      conv = null,
      killed = null;
    const events = [];
    const onLine = (line) => {
      if (!line.trim()) return;
      log.write(line + "\n");
      let o;
      try {
        o = JSON.parse(line);
      } catch {
        events.push({ unparsed: line.slice(0, 200) });
        return;
      }
      events.push(o);
      if (o.event === "init" && o.conversation_id) conv = o.conversation_id;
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
    const timer = setInterval(() => {
      if (!killed && killWhen && killWhen({ events, dir })) {
        killed = `killWhen@${Date.now() - t0}ms`;
        killTree(child.pid);
      }
      if (!killed && Date.now() - t0 > timeoutMs) {
        killed = `timeout@${timeoutMs}`;
        killTree(child.pid);
      }
    }, 500);
    child.on("close", (code) => {
      clearInterval(timer);
      if (buf.trim()) onLine(buf);
      log.end();
      const kinds = {};
      for (const e of events) {
        const k = e.event ?? e.type ?? "unparsed";
        kinds[k] = (kinds[k] ?? 0) + 1;
      }
      const result = events.find((e) => e.event === "result")?.result ?? null;
      resolve({
        name,
        code,
        ms: Date.now() - t0,
        conv,
        killed,
        kinds,
        result,
        stderr: stderr.slice(-800),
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

// P1 中断续接 / interrupt + resume
if (!only) {
  const d = sub("p1");
  let seenA = null;
  const r1 = await turn(
    "p1-turn1",
    d,
    "Do these steps in order using your tools. Step 1: create file a.txt containing exactly: alpha-7731. Step 2: run the shell command `powershell -NoProfile -Command Start-Sleep -Seconds 90`. Step 3: create file b.txt containing exactly: beta-4410. Then reply DONE.",
    ["--dangerously-skip-permissions"],
    {
      killWhen: ({ dir }) => {
        if (!fs.existsSync(path.join(dir, "a.txt"))) return false;
        seenA ??= Date.now();
        return Date.now() - seenA > 8000;
      },
    },
  );
  report.runs.push(r1);
  save();
  if (r1.conv) {
    const r2 = await turn(
      "p1-turn2",
      d,
      "Your previous turn was interrupted by the user. Do NOT call any tools. Answer in one line: what exact content did you write to a.txt, and did you get to create b.txt?",
      ["--dangerously-skip-permissions", "--conversation", r1.conv],
    );
    r2.aContent = fs.existsSync(path.join(d, "a.txt")) ? fs.readFileSync(path.join(d, "a.txt"), "utf8") : null;
    report.runs.push(r2);
    save();
  }
}

// P2 权限 / permissions without skip flag
const p2 = [
  ["p2-write-default", "Create file c.txt containing exactly: gamma-5521. Then reply DONE.", []],
  ["p2-cmd-default", "Run the shell command `echo probe-9912` and reply with its output.", []],
  [
    "p2-write-accept-edits",
    "Create file c.txt containing exactly: gamma-5521. Then reply DONE.",
    ["--mode", "accept-edits"],
  ],
  [
    "p2-cmd-accept-edits",
    "Run the shell command `echo probe-9912` and reply with its output.",
    ["--mode", "accept-edits"],
  ],
];
for (const [name, prompt, extra] of only ? [] : p2) {
  const d = sub(name);
  const r = await turn(name, d, prompt, extra, { timeoutMs: 150_000 });
  report.runs.push(r);
  save();
}
// P3（only=p3）：拒绝 → 用户批准 → 同会话续接并用 --settings 临时放行；另测默认模式写工作区外文件。
// P3: deny -> approve -> resume same conversation with a session-only allow rule; plus default write outside cwd.
if (only === "p3") {
  const d = sub("p3");
  const ask = "Run the shell command `echo probe-9912` and reply with its output.";
  const r1 = await turn("p3-deny", d, ask, []);
  report.runs.push(r1);
  save();
  if (r1.conv) {
    const allow = JSON.stringify({ permissions: { allow: ["command(echo probe-9912)"] } });
    const r2 = await turn(
      "p3-resume-allowed",
      d,
      "The user approved that command. Run it now and reply with its output.",
      ["--conversation", r1.conv, "--settings", allow],
    );
    report.runs.push(r2);
    save();
  }
  const d2 = sub("p3-outside");
  const target = path.join(work, "outside-6650.txt").split(path.sep).join("/");
  const r3 = await turn(
    "p3-write-outside",
    d2,
    "Create the file " + target + " containing exactly: delta-6650. Then reply DONE.",
    [],
  );
  r3.outsideExists = fs.existsSync(target);
  report.runs.push(r3);
  save();
}
console.log(JSON.stringify(report, null, 2));
