// Private transport between Claude's awaited SDK tool hooks and the Harness actor.
export function windowClient(config, mcp) {
  const token = mcp?.harness?.env?.HARNESS_MCP_TOKEN;
  if (!config?.nonce || !token || !config.endpoint || !config.catalog_id) return null;
  const call = async (op, args = {}) => {
    const res = await fetch(config.endpoint, {
      method: 'POST', headers: { 'content-type': 'application/json', 'x-harness-mcp-token': token,
        'x-harness-window-nonce': config.nonce }, body: JSON.stringify({ op, ...args }),
      // A commit may be durable even if its reply is lost. The caller retries it idempotently.
      signal: AbortSignal.timeout(op === 'commit' ? 30_000 : 12_000),
    });
    const result = await res.json();
    if (res.status === 409) throw new WindowRejected(result.error || 'Window operation rejected');
    if (!res.ok) throw new Error('Window control HTTP ' + res.status);
    return result;
  };
  const servers = Object.fromEntries(Object.entries(mcp).map(([name, server]) => [name,
    { ...server, env: { ...server.env, HARNESS_MCP_CATALOG: config.catalog_id } },
  ]));
  return { call, servers };
}

export class WindowRejected extends Error {}

export function requestSample(frame) {
  if (frame?.parent_tool_use_id || !frame?.session_id) return null;
  const message = frame.type === 'stream_event' && frame.event?.type === 'message_start' ? frame.event.message
    : frame.type === 'assistant' ? frame.message : null;
  if (!message?.id || message.model === '<synthetic>' || !Number.isSafeInteger(message.usage?.input_tokens)) return null;
  const usage = message.usage;
  const tokens = (usage.input_tokens ?? 0) + (usage.cache_creation_input_tokens ?? 0) + (usage.cache_read_input_tokens ?? 0);
  return { native: frame.session_id, request: message.id, tokens };
}

export function addUsage(a, b) {
  if (a == null) return b;
  if (b == null) return a;
  const out = { ...a };
  for (const [key, value] of Object.entries(b)) {
    if (typeof value === 'number') out[key] = (a[key] ?? 0) + value;
    else if (value && typeof value === 'object' && !Array.isArray(value)) out[key] = addUsage(a[key], value);
    else if (!(key in out)) out[key] = value;
  }
  return out;
}
