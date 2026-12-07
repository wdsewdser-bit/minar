// Scripted Anthropic endpoint for hot_deploy_e2e.rs. Binds loopback, never forwards,
// and reports only counters/boolean witnesses from this synthetic conversation.
import { createServer } from 'node:http';
import { once } from 'node:events';
import { existsSync, readFileSync, renameSync, writeFileSync } from 'node:fs';

const [reportPath, releaseDir, beforeGate, afterGate] = process.argv.slice(2);
const withProcesses = Boolean(beforeGate && afterGate);
if (!reportPath || !releaseDir) throw Error('usage: hot-deploy-e2e-upstream.mjs <report-path> <candidate-release-dir>');

const fixtureKey = 'sk-ant-minar-synthetic-not-a-secret';
const tool = (ordinal, name, input) => ({
  id: 'toolu_01TESTDEPLOY' + String(ordinal).padStart(12, '0'),
  name: 'mcp__harness__' + name,
  input,
});
const deploy = tool(1, 'deploy_hot', { release_dir: releaseDir });
const read = tool(2, 'read', { path: 'fixture.txt' });
const start = tool(3, 'run_code', { code: `
  const daemon = await h.daemon_start('hot-dev', 'node synthetic-hot-dev-server.cjs', { max_log_lines: 5000 });
  for (let attempt = 0; attempt < 100; attempt++) {
    const logs = await h.daemon_logs('hot-dev', { lines: 5000 });
    if (logs.lines.some(line => line.text === 'stdout-hot-1') &&
        logs.lines.some(line => line.text === 'stderr-hot-1')) {
      console.log('hot-daemon-start:' + daemon.pid);
      return;
    }
  }
  throw Error('initial stdout/stderr not observed');
` });
const open = tool(4, 'browser', { steps: [
  { action: 'open', url: 'about:blank' },
  { action: 'eval', js: 'window.__hotMarker = 73' },
] });
const mutate = tool(5, 'browser', { steps: [
  { action: 'eval', js: 'window.__hotMarker += 5' },
] });
const steps = withProcesses ? [start, open, deploy, read, mutate, null, null] : [deploy, read, null];
const deployRequest = withProcesses ? 3 : 1;
const report = {
  requests: 0, models: [], tools: [], same_prefix: true,
  second_has_queued: false, second_has_verdict: false, third_has_read_result: false,
  error: null, gate: null, same_tab: false,
  daemon_pid_before: null, same_daemon_pid: false, complete_daemon_logs: false,

};
let firstPrefix;
const save = () => {
  const temp = reportPath + '.new';
  writeFileSync(temp, JSON.stringify(report));
  renameSync(temp, reportPath);
};
const emit = (res, event) => res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);

function reply(res, model, index, tool) {
  res.writeHead(200, { 'content-type': 'text/event-stream', 'request-id': `req_minar_hot_${index}` });
  emit(res, { type: 'message_start', message: {
    id: `msg_minar_hot_${index}`, model, type: 'message', role: 'assistant',
    content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 80, output_tokens: 1 },
  } });
  emit(res, { type: 'content_block_start', index: 0, content_block: tool
    ? { type: 'tool_use', id: tool.id, name: tool.name, input: {} } : { type: 'text', text: '' } });
  emit(res, { type: 'content_block_delta', index: 0, delta: tool
    ? { type: 'input_json_delta', partial_json: JSON.stringify(tool.input) }
    : { type: 'text_delta', text: 'hot deploy verified' } });
  emit(res, { type: 'content_block_stop', index: 0 });
  emit(res, { type: 'message_delta', delta: { stop_reason: tool ? 'tool_use' : 'end_turn', stop_sequence: null },
    usage: { output_tokens: 12 } });
  emit(res, { type: 'message_stop' });
  res.end();
}

function resultFor(messages, id) {
  for (const [index, message] of messages.entries()) {
    if (message.role !== 'user' || !Array.isArray(message.content)) continue;
    const result = message.content.find(b => b.type === 'tool_result' && b.tool_use_id === id && !b.is_error);
    if (result) return { index, result };
  }
}

function textOf(content) {
  return typeof content === 'string' ? content :
    Array.isArray(content) ? content.filter(b => b.type === 'text').map(b => b.text).join('\n') : '';
}

// Harness appends a separate [#N] history anchor text block to tool results.
// Only the first text block is the tool's JSON result; the anchor is not JSON.
function jsonResult(messages, call) {
  const content = resultFor(messages, call.id)?.result?.content;
  const primary = typeof content === 'string' ? content :
    Array.isArray(content) ? content.find(block => block.type === 'text')?.text : null;
  if (typeof primary !== 'string') throw Error('missing primary tool result');
  return JSON.parse(primary);
}

async function waitFor(path) {
  const deadline = Date.now() + 40_000;
  while (!existsSync(path)) {
    if (Date.now() >= deadline) throw Error('fixture gate timed out');
    await new Promise(resolve => setTimeout(resolve, 20));
  }
}

function browserResult(messages, call) {
  const result = jsonResult(messages, call);
  if (result.error) throw Error('browser call failed');
  return result.completed.at(-1).result;
}

function checkLogs(expected) {
  return tool(6, 'run_code', { code: `
    for (let attempt = 0; attempt < 100; attempt++) {
      const logs = await h.daemon_logs('hot-dev', { lines: 5000 });
      if (logs.total_lines < 2 * ${expected}) continue;
      let complete = !logs.truncated && logs.dropped_lines === 0 &&
        logs.total_lines === 2 * ${expected};
      for (const stream of ['stdout', 'stderr']) {
        const rows = logs.lines.filter(line => line.stream === stream);
        complete &&= rows.length === ${expected} &&
          rows.every((line, index) => line.text === stream + '-hot-' + (index + 1));
      }
      console.log('hot-daemon-finish:' + logs.pid + ':' + complete);
      return;
    }
    throw Error('daemon watcher did not collect the expected output');
  ` });
}

async function request(req, res) {
  const route = req.url.split('?')[0];
  if (req.method !== 'POST' || !['/v1/messages', '/v1/messages/count_tokens'].includes(route)) {
    res.writeHead(404).end();
    return;
  }
  if (req.headers['x-api-key'] !== fixtureKey) {
    report.error = 'unexpected fixture API key';
    save();
    res.writeHead(403).end();
    return;
  }
  if (route.endsWith('/count_tokens')) {
    req.resume();
    res.writeHead(200, { 'content-type': 'application/json' }).end('{"input_tokens":80}');
    return;
  }
  const index = ++report.requests;
  let nextTool = steps[index - 1];
  try {
    let raw = '';
    req.setEncoding('utf8');
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    if (index > steps.length || body.stream !== true ||
        typeof body.model !== 'string' || !Array.isArray(body.messages)) {
      throw Error('unexpected request');
    }
    report.models.push(body.model);
    const prefix = JSON.stringify([body.system, body.tools]);
    firstPrefix ??= prefix;
    report.same_prefix &&= prefix === firstPrefix;
    if (index === 1) {
      const names = new Set(body.tools?.map(tool => tool.name));
      report.catalog_has_deploy = names.has(deploy.name);
      report.catalog_has_read = names.has(read.name);
      report.catalog_has_run_code = names.has(start.name);
      report.catalog_has_browser = names.has(open.name);
      if (!report.catalog_has_deploy || !report.catalog_has_read ||
          (withProcesses && (!report.catalog_has_run_code || !report.catalog_has_browser))) {
        throw Error('first request lacks a scripted Harness tool');
      }
    }
    if (withProcesses && index === 3) {
      const daemon = textOf(resultFor(body.messages, start.id)?.result?.content);
      report.daemon_pid_before = Number(daemon.match(/hot-daemon-start:(\d+)/)?.[1]);
      if (!report.daemon_pid_before || browserResult(body.messages, open).data !== 73) {
        throw Error('missing daemon and browser setup witnesses');
      }
      report.gate = 'before_deploy';
      save();
      await waitFor(beforeGate);
    }
    if (index === deployRequest + 1) {
      const queued = resultFor(body.messages, deploy.id);
      // Both witnesses must name the same deploy. Only the second request
      // can prove the queued result was followed by a released SDK hook.
      try {
        const result = jsonResult(body.messages, deploy);
        report.second_has_queued = result.ok === true && result.status === 'queued' && Number.isSafeInteger(result.deploy_id);
        if (report.second_has_queued) {
          const marker = `[部署 ${result.deploy_id}] 已切换到 `;
          const tail = body.messages.slice(queued.index + 1).map(m => textOf(m.content)).join('\n');
          report.second_has_verdict = tail.split(marker).length === 2;
        }
      } catch { /* The report keeps the failed witness. */ }
      if (withProcesses && !report.second_has_verdict) throw Error('cutover did not complete');
    } else if (index === deployRequest + 2) {
      const result = resultFor(body.messages, read.id);
      report.third_has_read_result = textOf(result?.result?.content).includes('after-go fixture');
    }
    if (withProcesses && index === 6) {
      const initial = browserResult(body.messages, open);
      const resumed = browserResult(body.messages, mutate);
      if (!initial.tab || initial.tab !== resumed.tab || resumed.data !== 78) {
        throw Error('resumed CDP did not mutate the original tab');
      }
      report.same_tab = true;
      report.gate = 'after_browser';
      save();
      await waitFor(afterGate);
      const expected = Number(readFileSync(afterGate, 'utf8'));
      if (!Number.isSafeInteger(expected) || expected < 2) throw Error('invalid daemon witness count');
      nextTool = checkLogs(expected);
    }
    if (withProcesses && index === 7) {
      const logs = textOf(resultFor(body.messages, checkLogs(2).id)?.result?.content);
      const [, pid, complete] = logs.match(/hot-daemon-finish:(\d+):(true|false)/) ?? [];
      report.same_daemon_pid = Number(pid) === report.daemon_pid_before;
      report.complete_daemon_logs = complete === 'true';
    }
    report.tools.push(nextTool?.name ?? null);
    save();
    reply(res, body.model, index, nextTool);
  } catch (error) {
    report.error = 'invalid or unexpected model request: ' + error.message;
    save();
    if (!res.headersSent) res.writeHead(422);
    res.end();
  }
}

// Same Fetch bad-port table as the Rust SDK callback listener. Hold any
// rejected sockets until we've obtained a usable one, so port=0 won't reuse it.
const badPorts = new Set([
  0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42,
  43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109, 110, 111, 113, 115,
  117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427, 465, 512, 513, 514, 515,
  526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995,
  1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669,
  6679, 6697, 10080,
]);
save();
const rejected = [];
while (true) {
  const server = createServer(request);
  await once(server.listen(0, '127.0.0.1'), 'listening');
  const { port } = server.address();
  if (!badPorts.has(port)) {
    for (const item of rejected) item.close();
    console.log(`http://127.0.0.1:${port}`);
    break;
  }
  rejected.push(server);
}
