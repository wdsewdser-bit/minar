// Scripted Anthropic endpoint for hot_deploy_e2e.rs. Binds loopback, never forwards,
// and reports only counters/boolean witnesses from this synthetic conversation.
import { createServer } from 'node:http';
import { once } from 'node:events';
import { renameSync, writeFileSync } from 'node:fs';

const [reportPath, releaseDir] = process.argv.slice(2);
if (!reportPath || !releaseDir) throw Error('usage: hot-deploy-e2e-upstream.mjs <report-path> <candidate-release-dir>');

const fixtureKey = 'sk-ant-minar-synthetic-not-a-secret';
const steps = [
  { id: 'toolu_01TESTDEPLOY000000000001', name: 'mcp__harness__deploy_hot', input: { release_dir: releaseDir } },
  { id: 'toolu_01TESTDEPLOY000000000002', name: 'mcp__harness__read', input: { path: 'fixture.txt' } },
  null,
];
const report = {
  requests: 0, models: [], tools: [], same_prefix: true,
  second_has_queued: false, second_has_verdict: false, third_has_read_result: false,
  error: null,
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
  const tool = steps[index - 1];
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
    report.tools.push(tool?.name ?? null);
    const prefix = JSON.stringify([body.system, body.tools]);
    firstPrefix ??= prefix;
    report.same_prefix &&= prefix === firstPrefix;
    if (index === 2) {
      const queued = resultFor(body.messages, steps[0].id);
      // Both witnesses must name the same deploy. Only the second request
      // can prove the queued result was followed by a released SDK hook.
      try {
        const result = JSON.parse(textOf(queued?.result?.content));
        report.second_has_queued = result.ok === true && result.status === 'queued' && Number.isSafeInteger(result.deploy_id);
        if (report.second_has_queued) {
          const marker = `[部署 ${result.deploy_id}] 已切换到 `;
          const tail = body.messages.slice(queued.index + 1).map(m => textOf(m.content)).join('\n');
          report.second_has_verdict = tail.split(marker).length === 2;
        }
      } catch { /* The report keeps the failed witness. */ }
    } else if (index === 3) {
      const read = resultFor(body.messages, steps[1].id);
      report.third_has_read_result = textOf(read?.result?.content).includes('after-go fixture');
    }
    save();
    reply(res, body.model, index, tool);
  } catch {
    report.error = 'invalid or unexpected model request';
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
