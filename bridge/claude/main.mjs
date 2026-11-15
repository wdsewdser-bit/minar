// Claude 订阅桥接主进程：stdio 私有 JSON 行协议、唯一 stdin 读取器、非阻塞控制分发与在途排空退出。
// Claude bridge main process: stdio private JSON-line protocol, single stdin reader, non-blocking dispatch, graceful EOF drain.
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ClaudeBridgeSession } from './session.mjs';

export const PROTOCOL_VERSION = '1.0';

export function createBridgeServer({
  stdin = process.stdin,
  stdout = process.stdout,
  stderr = process.stderr,
  sessionOptions = {},
  onShutdown = null,
} = {}) {
  const writeLine = (obj) => {
    if (!stdout.writableEnded && !stdout.destroyed) {
      stdout.write(JSON.stringify(obj) + '\n');
    }
  };

  const session = new ClaudeBridgeSession({
    ...sessionOptions,
    emitEvent: (ev) => writeLine(ev),
  });

  const sendResponse = (id, result) => {
    writeLine({ type: 'response', id, ok: true, result });
  };

  const sendError = (id, err) => {
    writeLine({
      type: 'response',
      id,
      ok: false,
      error: {
        code: err?.code || 'INTERNAL_ERROR',
        message: err?.message || String(err),
        details: err?.details || (err?.from ? { from: err.from, to: err.to } : {}),
      },
    });
  };

  const inFlight = new Set();
  const trackDispatch = (req) => {
    const p = dispatch(req);
    inFlight.add(p);
    p.finally(() => inFlight.delete(p));
    return p;
  };

  async function waitForInFlight() {
    while (inFlight.size > 0) {
      await Promise.allSettled([...inFlight]);
    }
  }

  async function dispatch(req) {
    const id = req?.id ?? null;
    const op = req?.op;
    const params = req?.params || {};
    if (!op || typeof op !== 'string') {
      sendError(id, { code: 'INVALID_REQUEST', message: 'Missing string "op" field' });
      return;
    }

    try {
      switch (op) {
        case 'ping':
          sendResponse(id, { pong: true, protocol_version: PROTOCOL_VERSION, state: session.state, ts: Date.now() });
          break;

        case 'initialize':
        case 'start': {
          const res = await session.initialize(params);
          sendResponse(id, { protocol_version: PROTOCOL_VERSION, ...res });
          break;
        }

        case 'status':
        case 'capabilities':
          sendResponse(id, session.getStatus());
          break;

        case 'send_turn':
        case 'rewind': {
          const turnHandle = await session.sendTurn(params);
          turnHandle.completion.catch(() => {});
          sendResponse(id, {
            accepted: turnHandle.accepted,
            turn_id: turnHandle.turn_id,
            transport: turnHandle.transport,
            rewind_used: turnHandle.rewind_used,
          });
          break;
        }

        case 'steer': {
          const res = await session.steer(params.content ?? '');
          sendResponse(id, res);
          break;
        }

        case 'interrupt': {
          const res = await session.interrupt(params.reason || 'rpc_interrupt');
          sendResponse(id, {
            interrupted: res.interrupted,
            transport: res.transport,
            ...(res.receipt !== undefined ? { receipt: res.receipt } : {}),
            ...(res.request_id ? { request_id: res.request_id } : {}),
          });
          break;
        }

        case 'strip_tail': {
          const res = session.stripTail(params);
          sendResponse(id, res);
          break;
        }

        case 'shutdown':
        case 'stop': {
          const res = await session.stop(params.reason || 'rpc_shutdown');
          sendResponse(id, res);
          cleanup();
          if (onShutdown) onShutdown();
          break;
        }

        default:
          sendError(id, { code: 'UNKNOWN_OP', message: `Unknown op: ${op}` });
      }
    } catch (err) {
      sendError(id, err);
    }
  }

  let buffer = '';
  let closed = false;

  const onData = (chunk) => {
    buffer += typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8');
    let nl;
    while ((nl = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      if (!line) continue;
      let parsed;
      try {
        parsed = JSON.parse(line);
      } catch (err) {
        sendError(null, { code: 'INVALID_JSON', message: `Malformed JSON request: ${err.message}` });
        continue;
      }
      void trackDispatch(parsed);
    }
  };

  const onEnd = () => {
    if (buffer.trim()) {
      const rest = buffer.trim();
      buffer = '';
      try {
        void trackDispatch(JSON.parse(rest));
      } catch (err) {
        sendError(null, { code: 'INVALID_JSON', message: `Malformed trailing JSON request: ${err.message}` });
      }
    }
  };

  const onError = (err) => {
    if (!stderr.writableEnded && !stderr.destroyed) {
      stderr.write(`[claude-bridge] stdin error: ${err?.message || err}\n`);
    }
  };

  const cleanup = () => {
    if (closed) return;
    closed = true;
    stdin.off('data', onData);
    stdin.off('end', onEnd);
    stdin.off('error', onError);
  };

  stdin.setEncoding?.('utf8');
  stdin.on('data', onData);
  stdin.on('end', onEnd);
  stdin.on('error', onError);

  return { session, cleanup, writeLine, waitForInFlight };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
if (isMain) {
  let exitScheduled = false;
  const server = createBridgeServer({
    onShutdown: () => {
      if (!exitScheduled) {
        exitScheduled = true;
        setImmediate(() => process.exit(0));
      }
    },
  });

  // stdin EOF 时先等待在途 dispatch 完成，再停机退出，防止响应未写出即退出或与 stop 竞态
  process.stdin.on('end', () => {
    if (exitScheduled) return;
    exitScheduled = true;
    void (async () => {
      await server.waitForInFlight();
      await server.session.stop('stdin_eof');
    })().finally(() => process.exit(0));
  });
}
