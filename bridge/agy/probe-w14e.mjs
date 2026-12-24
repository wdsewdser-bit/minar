// W14e 探针：Windows 命令行长度上限与 stdin stream-json 输入。/ W14e probe: argv length limit and stdin stream-json input.
// 第一段：--print=<长 prompt> 在 20k/31k/40k 字符下的表现；第二段：--print= + --input-format stream-json 经 stdin 送 40k prompt 与第二条消息。
import { spawnSync } from "node:child_process";

for (const n of [20000, 31000, 40000]) {
  const pad = "x".repeat(n - 80);
  const prompt = `Reply with exactly LEN_OK and nothing else. Ignore this padding: ${pad}`;
  const r = spawnSync(
    "agy",
    [
      `--print=${prompt}`,
      "--output-format",
      "stream-json",
      "--model",
      "gemini-4-hydrogen-low",
      "--agent",
      "harness-probe",
    ],
    { encoding: "utf8", windowsHide: true, timeout: 120000 },
  );
  const resp = ((r.stdout || "").match(/"response":"([^"]*)"/) || [])[1];
  console.log(
    n,
    "status",
    r.status,
    "err",
    r.error?.code ?? "",
    "resp",
    JSON.stringify(resp),
    "stderr",
    (r.stderr || "").slice(-150).replace(/\n/g, " "),
  );
}

// --- stdin ---

const t = (n) => `Reply with exactly STDIN_OK${n} and nothing else. Ignore this padding: ${"x".repeat(40000)}`;
const shapes = [
  (m) => ({ content: m }),
  (m) => ({ text: m }),
  (m) => ({ role: "user", content: m }),
  (m) => ({ content: [{ type: "text", text: m }] }),
  (m) => ({ parts: [{ text: m }] }),
];
for (const [i, f] of shapes.entries()) {
  const lines =
    [
      JSON.stringify({ event: "user", message: f(t("A")) }),
      JSON.stringify({ event: "user", message: f("Reply with exactly SECOND_OK and nothing else.") }),
    ].join("\n") + "\n";
  const r = spawnSync(
    "agy",
    [
      "--print=",
      "--input-format",
      "stream-json",
      "--output-format",
      "stream-json",
      "--model",
      "gemini-4-hydrogen-low",
      "--agent",
      "harness-probe",
    ],
    { input: lines, encoding: "utf8", windowsHide: true, timeout: 180000 },
  );
  const resps = [...(r.stdout || "").matchAll(/"response":"([^"]*)"/g)].map((m) => m[1]);
  const convs = new Set([...(r.stdout || "").matchAll(/"conversation_id":"([^"]+)"/g)].map((m) => m[1]));
  console.log(
    i,
    JSON.stringify(f("<t>")),
    "status",
    r.status,
    "resps",
    JSON.stringify(resps),
    "convs",
    convs.size,
    "err",
    (r.stderr || "").trim().slice(-200).replace(/\n/g, " "),
  );
  if (resps.some((x) => x.includes("STDIN_OK"))) break;
}
