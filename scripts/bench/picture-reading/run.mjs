// Can a model read the pictures that Minar draws of large texts?
//
//   node scripts/bench/picture-reading/run.mjs --cli claude --model claude-opus-5-6 --effort medium --rounds 3
//   node scripts/bench/picture-reading/run.mjs --cli codex --model gpt-6.3-astra --effort medium --rounds 3
//   node scripts/bench/picture-reading/run.mjs --cli claude --model claude-opus-5-6 --style compact
//
// Without --style, GPT gets roomy pictures and every other model standard ones, as in Minar.
//
// Needs the Claude Code CLI or the Codex CLI, signed in: the calls use your subscription or key. A round is five calls.
// Each call shows the pictures of one text of this folder and asks for six of its lines. A line counts when every
// character is right. After a change of the drawing, draw the pictures again with draw.mjs.

import { spawn } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { isMain } from "../../../bridge/is-main.mjs";

const dir = import.meta.dirname;

/** How the pictures of a style were drawn. Each style has a folder of its own. */
export const STYLES = {
  roomy: "gpt",
  standard: "claude",
  proportional: "claude",
  ditto: "claude",
  condensed: "claude",
  compact: "claude",
};

/** The lines that a model has to copy. They were drawn by lot before the first run. */
export const QUESTIONS = {
  "code-1": [19, 71, 82, 144, 162, 262],
  "code-2": [3, 7, 32, 59, 89, 163],
  chinese: [3, 9, 38, 55, 133, 173],
  "commits-1": [8, 29, 37, 43, 58, 88],
  "commits-2": [17, 19, 25, 46, 50, 51],
};

/** Without the spaces at both ends, which the question leaves out. */
export function truth(name) {
  const lines = readFileSync(join(dir, name + ".txt"), "utf8").split("\n");
  return Object.fromEntries(QUESTIONS[name].map((n) => [n, lines[n - 1].slice(lines[n - 1].indexOf("|") + 1).trim()]));
}

/** The lines that are right, and what the model wrote for the others. */
export function grade(name, answer) {
  let given = {};
  try {
    given = JSON.parse(answer.slice(answer.indexOf("{"), answer.lastIndexOf("}") + 1));
  } catch {
    // No JSON: every line is wrong.
  }
  const lines = Object.entries(truth(name)).map(([n, text]) => ({ n, text, read: String(given[n] ?? "").trim() }));
  return { right: lines.filter((l) => l.read === l.text).length, wrong: lines.filter((l) => l.read !== l.text) };
}

export function question(name, style) {
  const legend = readFileSync(join(dir, style, name + ".legend.txt"), "utf8");
  return (
    "The pictures show a text, page after page. " +
    legend +
    '\n\nEach line starts with its number and "|". Copy these lines exactly, character for character, without the ' +
    "number, the bar, the spaces at the start and the ¶: " +
    QUESTIONS[name].join(", ") +
    ". Do not use any tool. Answer only with a JSON object from the line number to its text."
  );
}

export const pictures = (name, style) =>
  readdirSync(join(dir, style))
    .filter((file) => file.startsWith(name + ".page"))
    .sort()
    .map((file) => join(dir, style, file));

function call(command, args, input, cwd) {
  // On Windows npm installs a .cmd file, which only a shell can start.
  const shell = process.platform === "win32";
  const quoted = args.map((arg) => (/^[\w.:=/\\-]+$/.test(arg) ? arg : '"' + arg + '"'));
  const options = { cwd, shell, stdio: ["pipe", "pipe", "pipe"] };
  return new Promise((resolve, reject) => {
    const child = shell ? spawn([command, ...quoted].join(" "), options) : spawn(command, args, options);
    let out = "";
    let err = "";
    child.stdout.setEncoding("utf8").on("data", (text) => (out += text));
    child.stderr.setEncoding("utf8").on("data", (text) => (err += text));
    child.on("error", reject);
    child.on("close", (code) => (code === 0 ? resolve(out) : reject(new Error((err || out).slice(-600)))));
    child.stdin.end(input);
  });
}

const events = (out) =>
  out
    .split("\n")
    .filter((line) => line.startsWith("{"))
    .map((line) => JSON.parse(line));

const ASK = {
  async claude(name, { model, effort, style }, cwd) {
    const image = (file) => {
      const source = { type: "base64", media_type: "image/png", data: readFileSync(file, "base64") };
      return { type: "image", source };
    };
    const content = [...pictures(name, style).map(image), { type: "text", text: question(name, style) }];
    const args = ["-p", "--model", model, "--effort", effort, "--tools", "", "--setting-sources", "", "--verbose"];
    args.push("--strict-mcp-config", "--no-session-persistence", "--system-prompt", "You answer the question.");
    args.push("--input-format", "stream-json", "--output-format", "stream-json");
    const input = JSON.stringify({ type: "user", message: { role: "user", content } }) + "\n";
    const result = events(await call("claude", args, input, cwd)).findLast((event) => event.type === "result");
    return { answer: result.result ?? "", output: result.usage.output_tokens };
  },
  async codex(name, { model, effort, style }, cwd) {
    const args = ["exec", "--ignore-user-config", "--ephemeral", "--skip-git-repo-check", "-s", "read-only", "--json"];
    args.push("-m", model, "-c", "model_reasoning_effort=" + effort, "-C", cwd);
    for (const file of pictures(name, style)) args.push("-i", file);
    const all = events(await call("codex", [...args, "--", "-"], question(name, style), cwd));
    const answer = all.findLast((event) => event.item?.type === "agent_message")?.item.text ?? "";
    return { answer, output: all.findLast((event) => event.usage)?.usage.output_tokens };
  },
};

async function main() {
  const { values } = parseArgs({
    options: {
      cli: { type: "string", default: "claude" },
      model: { type: "string", default: "claude-opus-5-6" },
      effort: { type: "string", default: "medium" },
      rounds: { type: "string", default: "1" },
      style: { type: "string" },
      save: { type: "string" },
    },
  });
  const ask = ASK[values.cli];
  if (!ask) throw new Error("--cli is claude or codex");
  values.style ??= values.cli === "codex" ? "roomy" : "standard";
  if (!Object.hasOwn(STYLES, values.style)) throw new Error("--style is " + Object.keys(STYLES).join(", "));
  const names = Object.keys(QUESTIONS);
  const cwd = mkdtempSync(join(tmpdir(), "picture-reading-"));
  const saved = [];
  try {
    for (let round = 1; round <= Number(values.rounds); round++) {
      const answers = await Promise.all(names.map((name) => ask(name, values, cwd)));
      const grades = names.map((name, i) => grade(name, answers[i].answer));
      const right = grades.reduce((sum, g) => sum + g.right, 0);
      const output = answers.reduce((sum, a) => sum + (a.output ?? 0), 0);
      const each = names.map((name, i) => name + " " + grades[i].right + "/6").join(", ");
      console.log("round " + round + ": " + right + "/30 lines right (" + each + "), " + output + " output tokens");
      for (const { n, text, read } of grades.flatMap((g) => g.wrong)) {
        console.log("  line " + n + "\n    text: " + text + "\n    read: " + read);
      }
      saved.push({
        round,
        right,
        output,
        answers: Object.fromEntries(names.map((name, i) => [name, answers[i].answer])),
      });
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true });
    if (values.save) writeFileSync(values.save, JSON.stringify({ ...values, rounds: saved }, null, 2) + "\n");
  }
}

if (isMain(import.meta.url)) await main();
