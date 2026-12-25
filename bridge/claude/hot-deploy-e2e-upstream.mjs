// Scripted Anthropic endpoint for hot_deploy_e2e.rs. Binds loopback, never forwards,
// and reports only counters, boolean witnesses and an unexpected tool answer of this synthetic conversation.

import { once } from "node:events";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";

const [reportPath, releaseDir, beforeGate, afterGate] = process.argv.slice(2);
const withApproval = beforeGate === "--approval";
const withRefresh = beforeGate === "--bridge-refresh";
const withKeeperWait = beforeGate === "--keeper-wait";
const withTimer = beforeGate === "--timer-keeper-runcode";
const withKeeperRunCode = withTimer || beforeGate === "--keeper-runcode" || beforeGate === "--cancel-keeper-runcode";
const cancelRunCode = beforeGate === "--cancel-keeper-runcode";
const withKeeperBash = beforeGate === "--keeper-bash" || withKeeperRunCode;
// The child is held inside one model message (no tool-batch boundary) until the new brain serves.
const thinkingChild = beforeGate === "--thinking-child";
const backgroundChild = beforeGate === "--background-child" || thinkingChild;
const busyChildren = beforeGate === "--busy-children";
const withChild = beforeGate === "--child" || backgroundChild || busyChildren;
const withProcesses = Boolean(beforeGate && afterGate && !withChild && !withKeeperBash);
if (!reportPath || !releaseDir) throw Error("usage: hot-deploy-e2e-upstream.mjs <report-path> <candidate-release-dir>");

const fixtureKey = "sk-ant-minar-synthetic-not-a-secret";
const tool = (ordinal, name, input) => ({
  id: "toolu_01TESTDEPLOY" + String(ordinal).padStart(12, "0"),
  name: "mcp__harness__" + name,
  input,
});
/** Script text that runs `look` until it returns. A busy machine needs seconds to start a program. */
const lookUntilSeen = (look, failure) => `
  for (const until = Date.now() + 40_000; ; ) {
    ${look}
    if (Date.now() > until) throw Error('${failure}');
    await new Promise(resolve => setTimeout(resolve, 50));
  }
`;
const deploy = tool(1, "deploy_hot", { release_dir: releaseDir });
const write = tool(7, "write", {
  path: "approval-witness.txt",
  content: "approved after GO",
  rationale: "Write the synthetic approval witness.",
});
const read = tool(2, "read", { path: "fixture.txt" });
const childCall = tool(20, "subagent", {
  task: "Read fixture.txt and return the synthetic child witness.",
  tier: "low",
  context: "fresh",
  background: backgroundChild,
  allow_write: false,
  timeout_ms: 240000,
});
const childAfterGo = tool(21, "read", { path: "fixture.txt" });
const start = tool(3, "run_code", {
  code: `
  const daemon = await h.daemon_start('hot-dev', 'node synthetic-hot-dev-server.cjs', { max_log_lines: 5000 });
  ${lookUntilSeen(
    `
    const { lines } = await h.daemon_logs('hot-dev', { lines: 5000 });
    if (['stdout-hot-1', 'stderr-hot-1'].every(text => lines.some(line => line.text === text))) {
      return console.log('hot-daemon-start:' + daemon.pid);
    }`,
    "initial stdout/stderr not observed",
  )}
`,
});
const startWaitDaemon = tool(8, "run_code", {
  code: `
  const daemon = await h.daemon_start('hot-dev', 'node synthetic-hot-dev-server.cjs');
  ${lookUntilSeen(
    `
    const { lines } = await h.daemon_logs('hot-dev', { lines: 5000 });
    if (lines.some(line => line.text === 'stdout-hot-1')) return console.log('keeper-job:' + daemon.job_id);`,
    "daemon printed nothing",
  )}
`,
});
const waitJob = (id, ordinal = 9) => tool(ordinal, "job", { action: "wait", job_id: id, wait_ms: 180000 });
const open = tool(4, "browser", {
  steps: [
    { action: "open", url: "about:blank" },
    { action: "eval", js: "window.__hotMarker = 73" },
  ],
});
const mutate = tool(5, "browser", { steps: [{ action: "eval", js: "window.__hotMarker += 5" }] });
const bash = tool(10, "bash", { cmd: "node synthetic-hot-bash.cjs", background: true, timeout_ms: 180000 });
const runCodeBash = tool(11, "run_code", {
  code: `const b = await h.bash('node synthetic-hot-bash.cjs');
    ${
      withTimer
        ? `
      await h.write('timer-started.txt', 'waiting');
      for (;;) {
        await new Promise(resolve => setTimeout(resolve, 3000));
        if ((await h.read('timer-gate.txt')).numbered_content.includes('released')) break;
      }`
        : ""
    }
    const read = await h.read('fixture.txt');
    return {stdout:b.stdout,stderr:b.stderr,code:b.exit_code,witness:read.numbered_content};`,
  background: true,
  timeout_ms: 180000,
});
const launch = withKeeperRunCode ? runCodeBash : bash;
const steps = withKeeperBash
  ? [launch, null, null, ...(cancelRunCode ? [null, null] : [])]
  : withApproval
    ? [write, null]
    : withKeeperWait
      ? [startWaitDaemon, null, null, null]
      : withProcesses
        ? [start, open, deploy, read, mutate, null, null]
        : [deploy, read, null, ...(withRefresh ? [null] : [])];
const deployRequest = withProcesses ? 3 : 1;
const report = {
  requests: 0,
  models: [],
  tools: [],
  same_prefix: true,
  second_has_queued: false,
  second_has_verdict: false,
  third_has_read_result: false,
  error: null,
  gate: null,
  same_tab: false,
  daemon_pid_before: null,
  same_daemon_pid: false,
  complete_daemon_logs: false,
};
let firstPrefix;
const save = () => {
  const temp = reportPath + ".new";
  writeFileSync(temp, JSON.stringify(report));
  renameSync(temp, reportPath);
};
const emit = (res, event) => res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);

function reply(res, model, index, tool, answer = "hot deploy verified") {
  const calls = tool ? [tool].flat() : [];
  const blocks = calls.length
    ? calls.map(({ id, name, input }) => [
        { type: "tool_use", id, name, input: {} },
        { type: "input_json_delta", partial_json: JSON.stringify(input) },
      ])
    : [
        [
          { type: "text", text: "" },
          { type: "text_delta", text: answer },
        ],
      ];
  res.writeHead(200, { "content-type": "text/event-stream", "request-id": `req_minar_hot_${index}` });
  emit(res, {
    type: "message_start",
    message: {
      id: `msg_minar_hot_${index}`,
      model,
      type: "message",
      role: "assistant",
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 80, output_tokens: 1, ...(withRefresh && index === 4 && { cache_read_input_tokens: 64 }) },
    },
  });
  for (const [at, [content_block, delta]] of blocks.entries()) {
    emit(res, { type: "content_block_start", index: at, content_block });
    emit(res, { type: "content_block_delta", index: at, delta });
    emit(res, { type: "content_block_stop", index: at });
  }
  emit(res, {
    type: "message_delta",
    delta: { stop_reason: calls.length ? "tool_use" : "end_turn", stop_sequence: null },
    usage: { output_tokens: 12 },
  });
  emit(res, { type: "message_stop" });
  res.end();
}

// Streams one text message, then stalls mid-message until the gate file appears.
async function stallingReply(res, model, index) {
  const sse = { "content-type": "text/event-stream", "request-id": `req_minar_hot_${index}` };
  res.writeHead(200, sse);
  emit(res, {
    type: "message_start",
    message: {
      id: `msg_minar_hot_${index}`,
      model,
      type: "message",
      role: "assistant",
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 80, output_tokens: 1 },
    },
  });
  emit(res, { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
  emit(res, { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "thinking-part-one " } });
  report.gate = "child_live";
  report.stalled_mid_message = true;
  save();
  const deadline = Date.now() + 200_000;
  while (!existsSync(afterGate)) {
    if (Date.now() >= deadline) throw Error("stalled stream was never released");
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  emit(res, { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "thinking-part-two" } });
  emit(res, { type: "content_block_stop", index: 0 });
  emit(res, {
    type: "content_block_start",
    index: 1,
    content_block: { type: "tool_use", id: childAfterGo.id, name: childAfterGo.name, input: {} },
  });
  emit(res, {
    type: "content_block_delta",
    index: 1,
    delta: { type: "input_json_delta", partial_json: JSON.stringify(childAfterGo.input) },
  });
  emit(res, { type: "content_block_stop", index: 1 });
  emit(res, {
    type: "message_delta",
    delta: { stop_reason: "tool_use", stop_sequence: null },
    usage: { output_tokens: 20 },
  });
  emit(res, { type: "message_stop" });
  res.end();
  report.tools.push(childAfterGo.name);
  report.stalled_stream_finished = true;
  save();
}

function resultFor(messages, id) {
  for (const [index, message] of messages.entries()) {
    if (message.role !== "user" || !Array.isArray(message.content)) continue;
    const result = message.content.find((b) => b.type === "tool_result" && b.tool_use_id === id && !b.is_error);
    if (result) return { index, result };
  }
}

function textOf(content) {
  return typeof content === "string"
    ? content
    : Array.isArray(content)
      ? content
          .filter((b) => b.type === "text")
          .map((b) => b.text)
          .join("\n")
      : "";
}

// Harness appends a separate [#N] history anchor text block to tool results.
// Only the first text block is the tool's JSON result; the anchor is not JSON.
function jsonResult(messages, call) {
  const content = resultFor(messages, call.id)?.result?.content;
  const primary =
    typeof content === "string"
      ? content
      : Array.isArray(content)
        ? content.find((block) => block.type === "text")?.text
        : null;
  if (typeof primary !== "string") throw Error("missing primary tool result");
  return JSON.parse(primary);
}

async function waitFor(path) {
  const deadline = Date.now() + 40_000;
  while (!existsSync(path)) {
    if (Date.now() >= deadline) throw Error("fixture gate timed out");
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

function browserResult(messages, call) {
  const result = jsonResult(messages, call);
  if (result.error) throw Error("browser call failed");
  return result.completed.at(-1).result;
}

function checkLogs(expected) {
  return tool(6, "run_code", {
    code: lookUntilSeen(
      `
      const logs = await h.daemon_logs('hot-dev', { lines: 5000 });
      if (logs.total_lines >= 2 * ${expected}) {
        let complete = !logs.truncated && logs.dropped_lines === 0 &&
          logs.total_lines === 2 * ${expected};
        for (const stream of ['stdout', 'stderr']) {
          const rows = logs.lines.filter(line => line.stream === stream);
          complete &&= rows.length === ${expected} &&
            rows.every((line, index) => line.text === stream + '-hot-' + (index + 1));
        }
        return console.log('hot-daemon-finish:' + logs.pid + ':' + complete);
      }`,
      "daemon watcher did not collect the expected output",
    ),
  });
}

// Drive the private SDK and its parent's synchronous dispatch independently. Until the
// test observes the NEW keeper commit, the child keeps offering a normal tool boundary;
// no test-only hook and no assumption about the candidate's startup time.
const childPrefixes = new Map();
function childPair(body, res, index) {
  const parentResults = body.messages
    .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
    .filter((block) => block.type === "tool_result" && block.tool_use_id === childCall.id);
  const names = body.tools.map((t) => t.name);
  // A fresh readonly member cannot dispatch. The parent can, including on the
  // new notification turn where the former SDK process may already be idle.
  const parent = names.includes(childCall.name);
  const prefix = JSON.stringify([body.system, body.tools]);
  if (!childPrefixes.has(parent)) childPrefixes.set(parent, prefix);
  if (!backgroundChild || !parent || !report.background_admitted)
    report.same_prefix &&= childPrefixes.get(parent) === prefix;
  let next = null,
    answer = "hot deploy verified";
  if (index === 1) {
    if (!names.includes(childCall.name)) throw Error("parent lacks Harness subagent");
    report.catalog_has_deploy = names.includes(deploy.name);
    report.catalog_has_read = names.includes(read.name);
    next = childCall;
  } else if (parent && backgroundChild) {
    if (!report.background_admitted) {
      if (parentResults.length !== 1 || parentResults[0].is_error) throw Error("background child was not admitted");
      report.background_admitted = true;
      answer = "waiting for synthetic background child";
    } else {
      if (!JSON.stringify(body.messages).includes("synthetic child original report"))
        throw Error("background wake has no report");
      report.child_pair_finished = true;
    }
  } else if (parent) {
    if (
      parentResults.length !== 1 ||
      parentResults[0].is_error ||
      !textOf(parentResults[0].content).includes("synthetic child original report")
    ) {
      throw Error("original foreground dispatch did not receive exactly one child report");
    }
    report.child_pair_finished = true;
  } else {
    if (!names.includes(read.name)) throw Error("fresh child lacks Harness read");
    if (thinkingChild && !report.stalled_mid_message) return stallingReply(res, body.model, index);
    report.gate = "child_live";
    if (existsSync(afterGate)) {
      // Exactly one executed result must exist for the call issued after the stall.
      const results = body.messages
        .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
        .filter((b) => b.type === "tool_result" && b.tool_use_id === childAfterGo.id);
      if (thinkingChild && results.length !== 1) throw Error("stalled message tool ran " + results.length + " times");
      if (textOf(resultFor(body.messages, childAfterGo.id)?.result?.content).includes("after-go fixture")) {
        report.child_read_after_go = true;
        answer = "synthetic child original report";
      } else {
        next = childAfterGo;
      }
    } else {
      next = tool(100 + index, "read", { path: "fixture.txt" });
    }
  }
  report.tools.push(next?.name ?? null);
  save();
  reply(res, body.model, index, next, answer);
}

// Three background children whose commands overlap all the time. A (bash) and B (bash inside run_code) sit in one long
// command each until the new brain serves; C goes from one batch of two short commands to the next.
const busyNames = ["A", "B", "C"];
const busyDispatch = (name) =>
  tool(30 + busyNames.indexOf(name), "subagent", {
    task: `Busy child ${name}: run the scripted commands and report.`,
    tier: "low",
    context: "fresh",
    background: true,
    timeout_ms: 240000,
  });

function busyBatch(name, batch) {
  const ordinal = 1000 * (busyNames.indexOf(name) + 1) + 2 * batch;
  const step = (slot) => `${name}-${batch}-${slot}`;
  const cmd = (slot) => `node synthetic-busy-step.cjs ${step(slot)}${name === "C" ? "" : " long"}`;
  const bash = (slot) => ({
    step: step(slot),
    call: tool(ordinal + slot, "bash", { cmd: cmd(slot), timeout_ms: 240000 }),
  });
  const script = (slot) => ({
    step: step(slot),
    call: tool(ordinal + slot, "run_code", {
      code: `const run = await h.bash(${JSON.stringify(cmd(slot))}); return run.stdout;`,
      timeout_ms: 240000,
    }),
  });
  if (name === "C") return [bash(0), script(1)];
  return [name === "A" ? bash(0) : script(0)];
}

// How many batches the child has finished. Every call must have exactly one result, and it must be its own.
function busyBatchesDone(name, messages) {
  const results = messages
    .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
    .filter((block) => block.type === "tool_result");
  let batch = 0;
  for (let seen = 0; seen < results.length; batch++) {
    for (const { step, call } of busyBatch(name, batch)) {
      const own = results.filter((block) => block.tool_use_id === call.id);
      const text = textOf(own[0]?.content);
      if (own.length !== 1 || own[0].is_error || !text.includes("step " + step))
        throw Error(`command ${step} has ${own.length} results: ${text.slice(0, 300)}`);
      seen++;
    }
  }
  return batch;
}

function busyChild(body, res, index) {
  const name = textOf(body.messages[0].content).match(/Busy child ([ABC])/)?.[1];
  const names = body.tools.map((t) => t.name);
  const prefix = JSON.stringify([body.system, body.tools]);
  if (!childPrefixes.has(name)) childPrefixes.set(name, prefix);
  if (name || !report.background_admitted) report.same_prefix &&= childPrefixes.get(name) === prefix;
  let calls = null,
    answer = "hot deploy verified";
  if (index === 1) {
    report.catalog_has_deploy = names.includes(deploy.name);
    report.catalog_has_read = names.includes(read.name);
    calls = busyNames.map(busyDispatch);
  } else if (!name && !report.background_admitted) {
    if (!busyNames.every((child) => resultFor(body.messages, busyDispatch(child).id)))
      throw Error("a background child was not admitted");
    report.background_admitted = true;
    answer = "waiting for synthetic background children";
  } else if (!name) {
    const history = JSON.stringify(body.messages);
    report.child_pair_finished = busyNames.every((child) => history.includes(`synthetic report of child ${child}`));
  } else {
    const batch = busyBatchesDone(name, body.messages);
    if (name === "C" && batch > 0) report.gate = "child_live";
    // C runs one whole batch after the new brain serves, so its last commands start on that brain.
    if (name === "C" && existsSync(afterGate)) report.busy_last_batch ??= batch;
    const last = name === "C" ? (report.busy_last_batch ?? Infinity) : 0;
    if (batch <= last) calls = busyBatch(name, batch).map(({ call }) => call);
    else {
      if (name === "C") report.child_read_after_go = true;
      answer = `synthetic report of child ${name}`;
    }
  }
  report.tools.push(...(calls?.map((call) => call.name) ?? [null]));
  save();
  reply(res, body.model, index, calls, answer);
}

async function request(req, res) {
  const route = req.url.split("?")[0];
  if (req.method !== "POST" || !["/v1/messages", "/v1/messages/count_tokens"].includes(route)) {
    res.writeHead(404).end();
    return;
  }
  if (req.headers["x-api-key"] !== fixtureKey) {
    report.error = "unexpected fixture API key";
    save();
    res.writeHead(403).end();
    return;
  }
  if (route.endsWith("/count_tokens")) {
    req.resume();
    res.writeHead(200, { "content-type": "application/json" }).end('{"input_tokens":80}');
    return;
  }
  const index = ++report.requests;
  let nextTool = steps[index - 1];
  try {
    let raw = "";
    req.setEncoding("utf8");
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    if (
      (!withChild && index > steps.length) ||
      body.stream !== true ||
      typeof body.model !== "string" ||
      !Array.isArray(body.messages)
    ) {
      throw Error("unexpected request");
    }
    report.models.push(body.model);
    if (busyChildren) return busyChild(body, res, index);
    if (withChild) return await childPair(body, res, index);
    if (withRefresh && index === 4) {
      const history = body.messages.map((m) => textOf(m.content)).join("\n");
      report.resumed_history =
        history.includes("hot deploy verified") && history.includes("Ask for the synthetic codeword again");
      if (!report.resumed_history) throw Error("the new bridge did not resume the native conversation");
      report.tools.push(null);
      save();
      return reply(res, body.model, index, null, "resumed codeword: SAPPHIRE");
    }
    const prefix = JSON.stringify([body.system, body.tools]);
    firstPrefix ??= prefix;
    report.same_prefix &&= prefix === firstPrefix;
    if (index === 1) {
      const names = new Set(body.tools?.map((tool) => tool.name));
      report.catalog_has_deploy = names.has(deploy.name);
      report.catalog_has_read = names.has(read.name);
      report.catalog_has_run_code = names.has(start.name);
      report.catalog_has_browser = names.has(open.name);
      if (
        !report.catalog_has_deploy ||
        !report.catalog_has_read ||
        (withApproval && !names.has(write.name)) ||
        (withProcesses && (!report.catalog_has_run_code || !report.catalog_has_browser))
      ) {
        throw Error("first request lacks a scripted Harness tool");
      }
    }
    if (withProcesses && index === 3) {
      const daemon = textOf(resultFor(body.messages, start.id)?.result?.content);
      report.daemon_pid_before = Number(daemon.match(/hot-daemon-start:(\d+)/)?.[1]);
      if (!report.daemon_pid_before || browserResult(body.messages, open).data !== 73) {
        throw Error("missing daemon and browser setup witnesses: " + daemon.slice(0, 500));
      }
      report.gate = "before_deploy";
      save();
      await waitFor(beforeGate);
    }
    if (withKeeperWait && index === 2) {
      const started = textOf(resultFor(body.messages, startWaitDaemon.id)?.result?.content);
      const id = started.match(/keeper-job:(notif-daemon-[0-9a-f-]{36})/)?.[1];
      if (!id?.startsWith("notif-daemon-")) throw Error("no keeper daemon launch handle: " + started.slice(0, 500));
      report.keeper_job_id = id;
      report.gate = "keeper_wait_tool";
      nextTool = waitJob(id);
      if (!body.tools?.some((t) => t.name === nextTool.name))
        throw Error("keeper wait tool is missing from the SDK catalog");
    }
    if (withKeeperWait && index === 3) {
      // The switch ends a blocked wait early; the job keeps running and the model waits again.
      const early = jsonResult(body.messages, waitJob(report.keeper_job_id));
      report.wait_ended_by_update =
        early.hot_update === true &&
        early.wait_interrupted === true &&
        early.job?.job_id === report.keeper_job_id &&
        early.job?.state === "running";
      if (!report.wait_ended_by_update) throw Error("the hot update did not end the blocked wait");
      nextTool = waitJob(report.keeper_job_id, 13);
    }
    if (withKeeperWait && index === 4) {
      const wait = waitJob(report.keeper_job_id, 13);
      const data = jsonResult(body.messages, wait);
      const replies = body.messages
        .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
        .filter((b) => b.type === "tool_result" && b.tool_use_id === wait.id);
      report.one_keeper_wait_result =
        replies.length === 1 &&
        data.job?.job_id === report.keeper_job_id &&
        data.job?.kind === "daemon" &&
        data.job?.state === "succeeded" &&
        data.job?.exit_code === 0;
      if (!report.one_keeper_wait_result) throw Error("missing original daemon exit result");
    }
    if (withKeeperBash) {
      if (index === 2) {
        const result = jsonResult(body.messages, launch);
        if (!result.background || !result.job_id) throw Error("bash did not start as a background job");
        report.bash_job_id = result.job_id;
        report.gate = "bash_started";
      } else if (cancelRunCode && index === 3) {
        nextTool = tool(12, "job", { action: "cancel", job_id: report.bash_job_id });
      } else if (cancelRunCode && index === 4) {
        const cancel = tool(12, "job", {});
        if (!jsonResult(body.messages, cancel).cancellation_requested) throw Error("adopted job was not cancelled");
      } else if (index === 3 || (cancelRunCode && index === 5)) {
        const latest = textOf(body.messages.at(-1)?.content);
        if (!latest.includes(report.bash_job_id) || !latest.includes("job(action: wait")) {
          throw Error("missing original bash job in completion input");
        }
      }
      report.tools.push(nextTool?.name ?? null);
      save();
      return reply(
        res,
        body.model,
        index,
        nextTool,
        index === 2
          ? "original bash turn done"
          : cancelRunCode && index === 4
            ? "cancel requested"
            : "hot deploy verified",
      );
    }
    if (withApproval && index === 2) {
      const results = body.messages
        .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
        .filter((b) => b.type === "tool_result" && b.tool_use_id === write.id);
      report.one_approved_result =
        results.length === 1 && !results[0].is_error && textOf(results[0].content).length > 0;
    } else if (!withApproval && !withKeeperWait && index === deployRequest + 1) {
      const queued = resultFor(body.messages, deploy.id);
      // Both witnesses must name the same deploy. Only the second request
      // can prove the queued result was followed by a released SDK hook.
      try {
        const result = jsonResult(body.messages, deploy);
        report.second_has_queued =
          result.ok === true && result.status === "queued" && Number.isSafeInteger(result.deploy_id);
        if (report.second_has_queued) {
          const marker = `[部署 ${result.deploy_id}] 已切换到 `;
          const tail = body.messages
            .slice(queued.index + 1)
            .map((m) => textOf(m.content))
            .join("\n");
          report.second_has_verdict = tail.split(marker).length === 2;
        }
      } catch {
        /* The report keeps the failed witness. */
      }
      if (withProcesses && !report.second_has_verdict) throw Error("cutover did not complete");
    } else if (!withKeeperWait && index === deployRequest + 2) {
      const result = resultFor(body.messages, read.id);
      report.third_has_read_result = textOf(result?.result?.content).includes("after-go fixture");
    }
    if (withProcesses && index === 6) {
      const initial = browserResult(body.messages, open);
      const resumed = browserResult(body.messages, mutate);
      if (!initial.tab || initial.tab !== resumed.tab || resumed.data !== 78) {
        throw Error("resumed CDP did not mutate the original tab");
      }
      report.same_tab = true;
      report.gate = "after_browser";
      save();
      await waitFor(afterGate);
      const expected = Number(readFileSync(afterGate, "utf8"));
      if (!Number.isSafeInteger(expected) || expected < 2) throw Error("invalid daemon witness count");
      nextTool = checkLogs(expected);
    }
    if (withProcesses && index === 7) {
      const logs = textOf(resultFor(body.messages, checkLogs(2).id)?.result?.content);
      const [, pid, complete] = logs.match(/hot-daemon-finish:(\d+):(true|false)/) ?? [];
      report.same_daemon_pid = Number(pid) === report.daemon_pid_before;
      report.complete_daemon_logs = complete === "true";
    }
    report.tools.push(nextTool?.name ?? null);
    save();
    reply(res, body.model, index, nextTool);
  } catch (error) {
    // Keep the first failure: the SDK retries, and a retry only adds 'unexpected request'.
    report.error ??= "invalid or unexpected model request: " + error.message;
    save();
    if (!res.headersSent) res.writeHead(422);
    res.end();
  }
}

// Same Fetch bad-port table as the Rust SDK callback listener. Hold any
// rejected sockets until we've obtained a usable one, so port=0 won't reuse it.
const badPorts = new Set([
  0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109, 110,
  111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532,
  540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061,
  6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
]);
save();
const rejected = [];
while (true) {
  const server = createServer(request);
  await once(server.listen(0, "127.0.0.1"), "listening");
  const { port } = server.address();
  if (!badPorts.has(port)) {
    for (const item of rejected) item.close();
    console.log(`http://127.0.0.1:${port}`);
    break;
  }
  rejected.push(server);
}
