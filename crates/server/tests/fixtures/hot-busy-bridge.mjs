// A Claude bridge whose model is a script: "DISPATCH" starts two children, and each of them runs one
// command after the other until the file `stop` appears, by turns in a shell of its own and in a script.
// Bridge, park gate and MCP adapter are the real ones. Like the SDK, the script starts the next tool of a
// batch only after the one before has ended.
//
// The same file also runs as one of those commands (`relay`) and as the keeper's status pipe (`verdict`).
import { randomUUID } from "node:crypto";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import net from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { createBridgeServer, finishBridgeOnEof } from "../../../../bridge/claude/main.mjs";
import { forwardToolCall } from "../../../../bridge/mcp/harness-tools.mjs";

const self = fileURLToPath(import.meta.url).replaceAll("\\", "/");
const nearlyUsed = { rateLimitType: "five_hour", utilization: 0.97, resetsAt: Math.ceil(Date.now() / 1000) + 3600 };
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

  async function* batch(calls, results, who) {
    const id = "msg-" + randomUUID();
    if (existsSync("quota-high")) yield frame({ type: "rate_limit_event", rate_limit_info: nearlyUsed });
    yield frame({ type: "stream_event", event: { type: "message_start", message: message(id, []) } });
    // The model thinks for as long as the test wants it to.
    while (existsSync(`think-${who}`)) {
      writeFileSync(`thinking-${who}`, "");
      await delay(20);
    }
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
    for (const { hooks } of options.hooks?.PostToolBatch ?? [])
      for (const hook of hooks) await hook({ hook_event_name: "PostToolBatch", session_id: native }, undefined, {});
  }

  yield frame({ type: "system", subtype: "init" });
  const results = [];
  let reply = "noted";
  const child = /BUSY_([AB])/.exec(text)?.[1];
  if (text.includes("DISPATCH")) {
    const start = (who) => ["mcp__harness__subagent", { brief: `BUSY_${who}`, context: "fresh", background: true }];
    yield* batch([start("A"), start("B")], results);
    reply = "dispatched";
  } else if (child) {
    const command = (n) => `node "${self}" relay ${child} ${n}`;
    const shell = (n) => ["mcp__harness__bash", { cmd: command(n), timeout_ms: 120_000 }];
    const script = (n) => ["mcp__harness__run_code", { code: `return (await h.bash('${command(n)}')).stdout`, timeout_ms: 120_000 }];
    // While one child runs a shell, the other runs a script.
    const run = (n) => ((child === "A") === (n % 2 === 1) ? shell(n) : script(n));
    for (let n = 1; !existsSync("stop"); n += 2) yield* batch([run(n), run(n + 1)], results, child);
    const seen = results.map((text) => new RegExp(`ended-${child}-(\\d+)`).exec(text)?.[1] ?? `(${text})`);
    reply = `RESULTS_${child}:${seen.join(",")};`;
  }
  const id = "msg-" + randomUUID();
  yield frame({ type: "stream_event", event: { type: "message_start", message: message(id, []) } });
  yield frame({ type: "assistant", message: message(id, [{ type: "text", text: reply }]) });
  yield frame({ type: "stream_event", event: { type: "message_stop" } });
  yield frame({ type: "result", subtype: "success", is_error: false, stop_reason: "end_turn", result: reply, usage });
}
