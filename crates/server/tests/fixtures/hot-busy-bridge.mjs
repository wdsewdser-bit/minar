// A Claude bridge whose model is a script: "DISPATCH" starts two children, and each of them runs one
// command after the other until the file `stop` appears, by turns in a shell of its own and in a script.
// Bridge, park gate and MCP adapter are the real ones. Like the SDK, the script starts the next tool of a
// batch only after the one before has ended.
//
// The same file also runs as one of those commands (`relay`) and as the keeper's status pipe (`verdict`).
import { randomUUID } from "node:crypto";
import { appendFileSync, existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { createBridgeServer, finishBridgeOnEof } from "../../../../bridge/claude/main.mjs";
import { forwardToolCall } from "../../../../bridge/mcp/harness-tools.mjs";

const self = fileURLToPath(import.meta.url).replaceAll("\\", "/");
const nearlyUsed = { rateLimitType: "five_hour", utilization: 0.97, resetsAt: Math.ceil(Date.now() / 1000) + 3600 };
// The results that a child has read. It goes on with them in its next window.
const read = { A: [], B: [] };
const [mode, ...args] = process.argv.slice(2);
if (mode === "relay") await relay(args[0], Number(args[1]));
else if (mode === "verdict") verdict(args[0], args[1]);
else runBridge();

// Command n of one child ends only after the next command of the other child has started, so one of them
// always runs. A command whose partner never comes gives up after a while. Every other command takes as long
// as the test wants it to.
async function relay(who, n) {
  writeFileSync(`start-${who}-${n}`, "");
  const partner = who === "A" ? `start-B-${n}` : `start-A-${n + 1}`;
  for (let waited = 0; waited < 1_500 && !existsSync(partner); waited += 20) await delay(20);
  while (n % 2 && existsSync(`hold-${who}`)) {
    writeFileSync(`holding-${who}`, "");
    await delay(20);
  }
  appendFileSync(`log-${who}.txt`, `${n}\n`);
  console.log(`ended-${who}-${n}`);
}

// What a waiting adapter asks the keeper for. The test writes the verdict into the file, which is empty for
// a moment while that happens.
function verdict(pipe, file) {
  const status = () => readFileSync(file, "utf8") || "queued";
  net
    .createServer((socket) => {
      socket.on("error", () => {});
      socket.on("data", () => socket.end(JSON.stringify({ status: { status: status() } }) + "\n"));
    })
    .listen(pipe, () => console.log("listening"));
}

function runBridge() {
  let finished = false;
  const finish = () => {
    if (finished) return;
    finished = true;
    void finishBridgeOnEof(server);
  };
  const server = createBridgeServer({
    onShutdown: (code) => process.exit(code),
    onOutputClosed: finish,
    sessionOptions: {
      channel: "sdk",
      selfCheckFn: async () => ({
        sdk: { available: true, resume_session_at_supported: true },
        cli: { available: false },
        preferred_transport: "sdk",
        warnings: [],
      }),
      sdkQuery: ({ prompt, options }) => answer(prompt, options),
    },
  });
  process.stdin.on("end", finish);
}

/** The last answer of a window: both calls together, as a real model sends them. */
function asksForWindow(ended) {
  const entry = { task_id: "busy", title: "Commands", status: "in_progress", text: `${ended} have ended.` };
  return [
    ["mcp__harness__ledger_append", { ...entry, next_step: "Run the next command." }],
    ["mcp__harness__context", { action: "new" }],
  ];
}

// The model thinks for as long as the test wants it to.
async function think(mark) {
  while (existsSync(`think-${mark}`)) {
    writeFileSync(`thinking-${mark}`, "");
    await delay(20);
  }
}

async function* answer(prompt, options) {
  let text = prompt;
  if (typeof prompt !== "string") {
    // No `for await`: leaving it would close the input, and a running turn can still get messages.
    const { value } = await prompt[Symbol.asyncIterator]().next();
    text = JSON.stringify(value.message.content);
  }
  const native = options.resume ?? options.sessionId ?? randomUUID();
  const model = options.model;
  const frame = (fields) => ({ session_id: native, parent_tool_use_id: null, uuid: randomUUID(), ...fields });
  const usage = { input_tokens: 1, output_tokens: 1 };
  const message = (id, content) => ({ id, type: "message", role: "assistant", model, content, usage });

  /** Returns what the bridge decides at the end of the batch. */
  async function* batch(calls, results, who) {
    const id = "msg-" + randomUUID();
    if (existsSync("quota-high")) yield frame({ type: "rate_limit_event", rate_limit_info: nearlyUsed });
    yield frame({ type: "stream_event", event: { type: "message_start", message: message(id, []) } });
    await think(who);
    const blocks = calls.map(([name, input], i) => ({ type: "tool_use", id: `${id}-${i}`, name, input }));
    for (const block of blocks) yield frame({ type: "assistant", message: message(id, [block]) });
    yield frame({ type: "stream_event", event: { type: "message_stop" } });
    const env = options.mcpServers.harness.env;
    for (const { id: toolId, name, input } of blocks) {
      const result = await forwardToolCall(
        env.HARNESS_MCP_ENDPOINT,
        env.HARNESS_MCP_TOKEN,
        { name: name.replace("mcp__harness__", ""), arguments: input, call_id: toolId },
        env.HARNESS_MCP_CATALOG,
        toolId,
        options.abortController?.signal,
      );
      results.push(result.content.map((part) => part.text).join(""));
      const block = { type: "tool_result", tool_use_id: toolId, content: result.content, is_error: result.isError };
      yield frame({ type: "user", message: { role: "user", content: [block] } });
    }
    const [hook] = options.hooks.PostToolBatch[0].hooks;
    return hook({ hook_event_name: "PostToolBatch", session_id: native }, undefined, {});
  }

  const result = (text, stop_reason) =>
    frame({ type: "result", subtype: "success", is_error: false, stop_reason, result: text, usage });
  async function* say(text, who) {
    const id = "msg-" + randomUUID();
    yield frame({ type: "stream_event", event: { type: "message_start", message: message(id, []) } });
    await think(`${who}-last`);
    yield frame({ type: "assistant", message: message(id, [{ type: "text", text }]) });
    yield frame({ type: "stream_event", event: { type: "message_stop" } });
    yield result(text, "end_turn");
  }

  yield frame({ type: "system", subtype: "init" });
  const child = /BUSY_([AB])/.exec(text)?.[1];
  if (text.includes("DISPATCH")) {
    const task = (who) => ({ name: who, brief: `BUSY_${who}`, context: "fresh", background: true });
    const start = (who) => ["mcp__harness__subagent", task(who)];
    yield* batch([start("A"), start("B")], []);
    return yield* say("dispatched");
  }
  if (child) {
    const command = (n) => `node "${self}" relay ${child} ${n}`;
    const shell = (n) => ["mcp__harness__bash", { cmd: command(n), timeout_ms: 120_000 }];
    const script = (n) => ["mcp__harness__run_code", { code: `return (await h.bash('${command(n)}')).stdout`, timeout_ms: 120_000 }];
    // While one child runs a shell, the other runs a script.
    const run = (n) => ((child === "A") === (n % 2 === 1) ? shell(n) : script(n));
    const results = read[child];
    writeFileSync(`prompt-${child}.txt`, text);
    rmSync(`window-${child}`, { force: true });
    while (!existsSync("stop")) {
      if (existsSync(`question-${child}`)) {
        rmSync(`question-${child}`);
        yield* batch([["mcp__harness__ask_parent", { text: `QUESTION_${child}`, mode: "continue" }]], [], child);
      }
      const asks = existsSync(`window-${child}`);
      const n = results.length + 1;
      const decision = yield* batch(asks ? asksForWindow(n - 1) : [run(n), run(n + 1)], asks ? [] : results, child);
      if (decision.continue === false) return yield result("", "tool_use");
      if (asks && !decision.hookSpecificOutput) {
        // Nobody told the model why its window stays. It ends its turn, because it expects the next one to go on.
        writeFileSync(`unanswered-${child}`, "");
        return yield* say("The next window goes on.");
      }
    }
    const seen = results.map((text) => new RegExp(`ended-${child}-(\\d+)`).exec(text)?.[1] ?? `(${text})`);
    return yield* say(`RESULTS_${child}:${seen.join(",")};`, child);
  }
  yield* say("noted");
}
