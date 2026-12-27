// The model of the hot switch tests: an Anthropic endpoint on this computer that plays one script. It checks what a
// model sees of a switch. The first thing that is wrong goes to the report, where the test finds it.
//
//   node provider.mjs <script> <directory> <new release>
//
// In the directory, report.json says where the script is, and a file gate-<place> lets it go on from there.

import assert from "node:assert/strict";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { json as readJson } from "node:stream/consumers";
import { setTimeout as sleep } from "node:timers/promises";
import { listen } from "../../../../../bridge/test/listen.mjs";

const [scriptName, directory, newRelease] = process.argv.slice(2);
const KEY = "sk-ant-minar-synthetic-not-a-secret";

const report = { requests: 0, place: null, job: null, finished: false, error: null };

function save() {
  writeFileSync(directory + "/report.new", JSON.stringify(report));
  // Windows does not replace a file that the test is reading at this moment.
  for (let tries = 0; ; tries++) {
    try {
      renameSync(directory + "/report.new", directory + "/report.json");
      return;
    } catch (error) {
      if (error.code !== "EPERM" || tries === 200) throw error;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5);
    }
  }
}

/** Tells the test where the script is. */
function arrive(place) {
  report.place = place;
  save();
}

/** Whether the test let the script go on from there. */
const open = (place) => existsSync(directory + "/gate-" + place);

/** Stays there until the test lets it go on, and returns what the test says. */
async function wait(place) {
  arrive(place);
  while (!open(place)) await sleep(20);
  return readFileSync(directory + "/gate-" + place, "utf8");
}

// What the model can say: a tool call, several calls at once, or a text.

const tool = (ordinal, name, input) => ({
  id: "toolu_01TESTDEPLOY" + String(ordinal).padStart(12, "0"),
  name: "mcp__harness__" + name,
  input,
});
const say = (text, more) => ({ text: [text], calls: [], ...more });
/** The last answer of every script. The test waits for it in the session. */
const DONE = "hot deploy verified";
const done = say(DONE, { last: true });

const deploy = tool(1, "deploy_hot", { release_dir: newRelease });
const read = tool(2, "read", { path: "fixture.txt" });

/** Script text that runs `look` until it returns. A busy computer needs seconds to start a program. */
const lookUntilSeen = (look, failure) => `
  for (const until = Date.now() + 40_000; ; ) {
    ${look}
    if (Date.now() > until) throw Error('${failure}');
    await new Promise(resolve => setTimeout(resolve, 50));
  }
`;

// What the model sees.

const textOf = (content) =>
  typeof content === "string"
    ? content
    : (content ?? [])
        .filter((block) => block.type === "text")
        .map((block) => block.text)
        .join("\n");

/** The answer to a call. There is exactly one, however many servers had a part in it. */
function result(body, call) {
  const blocks = body.messages.flatMap((message) => (Array.isArray(message.content) ? message.content : []));
  const answers = blocks.filter((block) => block.type === "tool_result" && block.tool_use_id === call.id);
  const what = call.name + " " + JSON.stringify(call.input).slice(0, 200);
  assert.equal(answers.length, 1, `${what} has ${answers.length} answers`);
  assert.ok(!answers[0].is_error, `${what} failed: ${textOf(answers[0].content).slice(0, 500)}`);
  return textOf(answers[0].content);
}

/** The answer of a tool that answers in JSON. Behind it, in a text of its own, Harness puts the number of the record. */
function jsonResult(body, call) {
  const text = result(body, call);
  return JSON.parse(text.slice(0, text.lastIndexOf("}") + 1));
}

function offers(body, ...calls) {
  const names = body.tools.map((offered) => offered.name);
  for (const { name } of calls) assert.ok(names.includes(name), `the model has no ${name}: ${names}`);
}

const sawFixture = (body, call) => assert.match(result(body, call), /after-go fixture/);

/** The call for the switch says "queued", and one message behind it says that the switch is done. */
function sawSwitch(body) {
  const queued = jsonResult(body, deploy);
  assert.deepEqual([queued.ok, queued.status, Number.isSafeInteger(queued.deploy_id)], [true, "queued", true]);
  const answered = ({ content }) => Array.isArray(content) && content.some((block) => block.tool_use_id === deploy.id);
  const later = body.messages.slice(body.messages.findIndex(answered) + 1).map((message) => textOf(message.content));
  const said = later.join("\n").split(`[Deployment ${queued.deploy_id}] Switched to `).length - 1;
  assert.equal(said, 1, `the model heard ${said} times of the switch: ${later}`);
}

// The scripts. Each part gets a request, yields what the model says to it, and gets the next request.

/** The model asks for the switch itself. A turn later the new bridge goes on with the same conversation. */
async function* refresh(body) {
  offers(body, deploy, read);
  body = yield deploy;
  sawSwitch(body);
  body = yield read;
  sawFixture(body, read);
  body = yield done;
  const history = body.messages.map((message) => textOf(message.content)).join("\n");
  for (const text of [DONE, "Ask for the synthetic codeword again"])
    assert.ok(history.includes(text), "the new bridge does not know: " + text);
  yield say("resumed codeword: SAPPHIRE", { cached: 64 });
}

async function* approval(body) {
  const write = tool(7, "write", {
    path: "approval-witness.txt",
    content: "approved after GO",
    rationale: "Write the synthetic approval witness.",
  });
  offers(body, deploy, read, write);
  body = yield write;
  assert.ok(result(body, write));
  yield done;
}

/** The model starts a dev server and opens a page, and asks for the switch. */
async function* daemonAndBrowser(body) {
  const start = tool(3, "run_code", {
    code: `
      const daemon = await h.daemon_start('dev', 'node dev-server.cjs', { max_log_lines: 5000 });
      ${lookUntilSeen(
        `const { lines } = await h.daemon_logs('dev', { lines: 5000 });
        if (['stdout-hot-1', 'stderr-hot-1'].every(text => lines.some(line => line.text === text))) {
          return console.log('dev server:' + daemon.pid);
        }`,
        "the first lines of the dev server are missing",
      )}`,
  });
  const page = (ordinal, ...steps) => tool(ordinal, "browser", { steps });
  const openPage = page(4, { action: "open", url: "about:blank" }, { action: "eval", js: "window.__hotMarker = 73" });
  const changePage = page(5, { action: "eval", js: "window.__hotMarker += 5" });
  const last = (call) => {
    const { error, completed } = jsonResult(body, call);
    assert.ok(!error, "the browser failed: " + error);
    return completed.at(-1).result;
  };

  offers(body, deploy, read, start, openPage);
  body = yield start;
  body = yield openPage;
  const pid = result(body, start).match(/dev server:(\d+)/)?.[1];
  assert.ok(pid, "no dev server: " + result(body, start).slice(0, 500));
  assert.equal(last(openPage).data, 73);
  await wait("before_switch");
  body = yield deploy;
  sawSwitch(body);
  body = yield read;
  sawFixture(body, read);
  body = yield changePage;
  const { tab } = last(openPage);
  assert.ok(tab);
  assert.deepEqual([last(changePage).tab, last(changePage).data], [tab, 78], "the page is another one");

  // The test has stopped the output of the dev server and says how many lines it wrote on each stream. The model ends
  // the dev server: if it ended with the test, that would be news, and the session would start another turn.
  const lines = Number(await wait("after_switch"));
  const logs = tool(6, "run_code", {
    code: lookUntilSeen(
      `const logs = await h.daemon_logs('dev', { lines: 5000 });
      if (logs.total_lines >= 2 * ${lines}) {
        const complete = stream => {
          const rows = logs.lines.filter(line => line.stream === stream);
          return rows.length === ${lines} && rows.every((line, index) => line.text === stream + '-hot-' + (index + 1));
        };
        const all = !logs.truncated && logs.dropped_lines === 0 && logs.total_lines === 2 * ${lines};
        const { state } = await h.daemon_stop('dev');
        console.log('dev server:' + logs.pid + ':' + (all && complete('stdout') && complete('stderr')) + ':' + state);
        return;
      }`,
      "the last lines of the dev server are missing",
    ),
  });
  body = yield logs;
  const end = result(body, logs);
  assert.ok(end.includes(`dev server:${pid}:true:stopped`), "lost lines, or it goes on: " + end.slice(0, 500));
  yield done;
}

/** The switch ends a wait for a daemon early. The daemon goes on, and the model waits again. */
async function* waitForDaemon(body) {
  const start = tool(8, "run_code", {
    code: `
      const daemon = await h.daemon_start('dev', 'node dev-server.cjs');
      ${lookUntilSeen(
        `const { lines } = await h.daemon_logs('dev', { lines: 5000 });
        if (lines.some(line => line.text === 'stdout-hot-1')) return console.log('job:' + daemon.job_id);`,
        "the dev server wrote nothing",
      )}`,
  });
  offers(body, deploy, read, start);
  body = yield start;
  const job = result(body, start).match(/job:(notif-daemon-[0-9a-f-]{36})/)?.[1];
  assert.ok(job, "no job of a daemon: " + result(body, start).slice(0, 500));
  const waits = [9, 13].map((ordinal) => tool(ordinal, "job", { action: "wait", job_id: job, wait_ms: 180000 }));
  offers(body, waits[0]);
  arrive("waiting");
  body = yield waits[0];
  const early = jsonResult(body, waits[0]);
  assert.deepEqual(
    [early.hot_update, early.wait_interrupted, early.job?.job_id, early.job?.state],
    [true, true, job, "running"],
    "the switch did not end the wait: " + JSON.stringify(early),
  );
  body = yield waits[1];
  const end = jsonResult(body, waits[1]).job;
  assert.deepEqual([end?.job_id, end?.kind, end?.state, end?.exit_code], [job, "daemon", "succeeded", 0]);
  yield done;
}

/** A command in the background: its end wakes the model. With `stop` the model stops it and sees the end at once. */
const background = (launch, stop) =>
  async function* (body) {
    offers(body, deploy, read, launch);
    body = yield launch;
    const started = jsonResult(body, launch);
    assert.ok(started.background && started.job_id, "not in the background: " + JSON.stringify(started));
    report.job = started.job_id;
    arrive("in_background");
    body = yield say("the command runs");
    if (stop) {
      const cancel = tool(12, "job", { action: "cancel", job_id: report.job });
      body = yield cancel;
      const answer = jsonResult(body, cancel);
      assert.ok(answer.cancellation_requested, "the new server cannot stop the job");
      assert.equal(answer.job?.state, "cancelled", "the answer does not tell the end: " + JSON.stringify(answer));
      yield done;
      return;
    }
    const notice = textOf(body.messages.at(-1).content);
    for (const text of [report.job, "job(action: wait"])
      assert.ok(notice.includes(text), `no ${text} in the notice: ${notice.slice(0, 500)}`);
    yield done;
  };

const runCode = (between = "") =>
  tool(11, "run_code", {
    code: `const command = await h.bash('node command.cjs');
      ${between}
      const read = await h.read('fixture.txt');
      return {stdout:command.stdout,stderr:command.stderr,code:command.exit_code,witness:read.numbered_content};`,
    background: true,
    timeout_ms: 180000,
  });
const WAIT_FOR_TIMER = `await h.write('timer-started.txt', 'waiting');
      for (;;) {
        await new Promise(resolve => setTimeout(resolve, 3000));
        if ((await h.read('timer-gate.txt')).numbered_content.includes('released')) break;
      }`;

// Children. Their first message has their name, so that every one plays a part of its own.

const reportOf = (name) => `synthetic report of child ${name}`;
const dispatch = (ordinal, name, more) =>
  tool(ordinal, "subagent", {
    task: `Synthetic child ${name}: play your part and report.`,
    tier: "low",
    context: "fresh",
    timeout_ms: 240000,
    ...more,
  });

/** Starts one child and waits for its report. */
async function* waitForChild(body) {
  const call = dispatch(20, "reader", { background: false, allow_write: false });
  offers(body, deploy, read, call);
  body = yield call;
  assert.ok(result(body, call).includes(reportOf("reader")), "no report: " + result(body, call).slice(0, 500));
  yield done;
}

/** Starts children in the background. Reports that come together wake the model once. */
const startChildren = (names, more) =>
  async function* (body) {
    const calls = names.map((name, at) => dispatch(30 + at, name, { background: true, ...more }));
    offers(body, deploy, read, ...calls);
    body = yield calls;
    body = yield say("waiting for synthetic children");
    for (let before = 0; ; ) {
      const history = JSON.stringify(body.messages);
      const reports = names.filter((name) => history.includes(reportOf(name))).length;
      assert.ok(reports > before, "the model was woken without a report");
      if (reports === names.length) break;
      before = reports;
      body = yield say(`${reports} of ${names.length} children have reported`);
    }
    yield done;
  };

/** Reads a file again and again until the switch is done, and once more. */
async function* reader(body) {
  offers(body, read);
  arrive("child_works");
  for (let n = 100; !open("child_works"); n++) body = yield tool(n, "read", { path: "fixture.txt" });
  body = yield read;
  sawFixture(body, read);
  yield say(reportOf("reader"));
}

/** Is in the middle of one message during the whole switch: no tool call ends there. */
async function* talker(body) {
  offers(body, read);
  body = yield {
    text: ["thinking-part-one ", "thinking-part-two"],
    pause: () => wait("child_works"),
    calls: [read],
  };
  sawFixture(body, read);
  yield say(reportOf("talker"));
}

/**
 * Children whose commands overlap all the time. A (bash) and B (bash inside run_code) sit in one long command each until
 * the switch is done; C goes from one pair of short commands to the next.
 */
const busy = (name) =>
  async function* (body) {
    const command = (batch, slot) => {
      const step = `${name}-${batch}-${slot}`;
      const cmd = `node busy-step.cjs ${step}${name === "C" ? "" : " long"}`;
      const ordinal = 1000 * (1 + "ABC".indexOf(name)) + 2 * batch + slot;
      const code = `const run = await h.bash(${JSON.stringify(cmd)}); return run.stdout;`;
      const inScript = name === "B" || slot === 1;
      const call = inScript
        ? tool(ordinal, "run_code", { code, timeout_ms: 240000 })
        : tool(ordinal, "bash", { cmd, timeout_ms: 240000 });
      return { step, call };
    };
    const played = [];
    let last = name === "C" ? Infinity : 0;
    for (let batch = 0; batch <= last; batch++) {
      const commands = (name === "C" ? [0, 1] : [0]).map((slot) => command(batch, slot));
      played.push(...commands);
      body = yield commands.map(({ call }) => call);
      for (const { step, call } of played)
        assert.ok(result(body, call).includes("step " + step), `${step} has the answer of another command`);
      if (name !== "C") continue;
      arrive("child_works");
      // One whole batch more, so that its commands start in the new server.
      if (last === Infinity && open("child_works")) last = batch + 1;
    }
    yield say(reportOf(name));
  };

const scripts = {
  refresh: { parent: refresh },
  approval: { parent: approval },
  daemon_and_browser: { parent: daemonAndBrowser },
  wait_for_daemon: { parent: waitForDaemon },
  command: {
    parent: background(tool(10, "bash", { cmd: "node command.cjs", background: true, timeout_ms: 180000 })),
  },
  run_code: { parent: background(runCode()) },
  run_code_timer: { parent: background(runCode(WAIT_FOR_TIMER)) },
  run_code_cancel: { parent: background(runCode(), true) },
  wait_for_child: { parent: waitForChild, reader },
  background_child: { parent: startChildren(["reader"], { allow_write: false }), reader },
  talking_child: { parent: startChildren(["talker"], { allow_write: false }), talker },
  busy_children: { parent: startChildren(["A", "B", "C"]), A: busy("A"), B: busy("B"), C: busy("C") },
};

const parts = new Map();

/** What the script says to this request. */
async function play(body) {
  const name = textOf(body.messages[0].content).match(/Synthetic child (\w+):/)?.[1] ?? "parent";
  const seen = JSON.stringify([body.system, body.tools]);
  let part = parts.get(name);
  if (!part) {
    part = { talk: scripts[scriptName][name](body), calls: [], seen: null };
    parts.set(name, part);
  }
  for (const call of part.calls) result(body, call);
  assert.ok(!part.seen || part.seen === seen, "the system prompt or the tools changed within a turn");
  const { value, done: over } = await part.talk.next(body);
  assert.ok(!over, "a request behind the end of the script");
  const answer = value.text ? value : { text: [], calls: [value].flat() };
  part.calls.push(...answer.calls);
  // Only a call goes on with the same turn.
  part.seen = answer.calls.length ? seen : null;
  if (answer.last) {
    report.finished = true;
    save();
  }
  return answer;
}

async function stream(res, model, index, { text, pause, calls, cached }) {
  const emit = (event) => res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
  const usage = { input_tokens: 80, output_tokens: 1, ...(cached && { cache_read_input_tokens: cached }) };
  const message = { id: "msg_hot_" + index, model, type: "message", role: "assistant", content: [], usage };
  const blocks = [];
  if (text.length) blocks.push([{ type: "text", text: "" }, text.map((part) => ({ type: "text_delta", text: part }))]);
  for (const { id, name, input } of calls)
    blocks.push([
      { type: "tool_use", id, name, input: {} },
      [{ type: "input_json_delta", partial_json: JSON.stringify(input) }],
    ]);

  res.writeHead(200, { "content-type": "text/event-stream", "request-id": "req_hot_" + index });
  emit({ type: "message_start", message: { ...message, stop_reason: null, stop_sequence: null } });
  for (const [at, [content_block, deltas]] of blocks.entries()) {
    emit({ type: "content_block_start", index: at, content_block });
    for (const [n, delta] of deltas.entries()) {
      if (n > 0) await pause();
      emit({ type: "content_block_delta", index: at, delta });
    }
    emit({ type: "content_block_stop", index: at });
  }
  const stop_reason = calls.length ? "tool_use" : "end_turn";
  emit({ type: "message_delta", delta: { stop_reason, stop_sequence: null }, usage: { output_tokens: 12 } });
  emit({ type: "message_stop" });
  res.end();
}

const server = createServer(async (req, res) => {
  const route = req.method + " " + req.url.split("?")[0];
  if (route === "POST /v1/messages/count_tokens") {
    req.resume();
    res.writeHead(200, { "content-type": "application/json" }).end('{"input_tokens":80}');
    return;
  }
  if (route !== "POST /v1/messages") {
    res.writeHead(404).end();
    return;
  }
  try {
    assert.ok(req.headers["x-api-key"] === KEY, "a request with another API key");
    const body = await readJson(req);
    assert.ok(body.stream === true && typeof body.model === "string" && Array.isArray(body.messages), "not a turn");
    const index = ++report.requests;
    await stream(res, body.model, index, await play(body));
  } catch (error) {
    // Only the first failure: the SDK asks again, and that is a request behind the end of the script.
    report.error ??= error.message;
    save();
    if (!res.headersSent) res.writeHead(422);
    res.end();
  }
});

save();
console.log(await listen(server));
