// Claude 订阅桥接主进程：stdio 私有 JSON 行协议、唯一 stdin 读取器、非阻塞控制分发。
// Claude bridge main process: stdio private JSON-line protocol, single stdin reader, non-blocking dispatch.
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ClaudeBridgeSession } from './session.mjs';

export const PROTOCOL_VERSION = '1.0';

/**
 * 创建桥接协议服务端（可绑定真实 process.stdin/stdout 或测试内存流）。
 * Create bridge protocol server bound to stdio or in-memory test streams.
 */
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
          // send_turn 不阻塞唯一 stdin 读取器；异步完成并推送 turn_completed / error 事件
          // send_turn does not block the single stdin reader; emits turn_completed / error asynchronously
          const turnHandle = await session.sendTurn(params);
          turnHandle.completion.catch(() => {
            // 终态错误已在 session.#runTurnLoop 内通过 error 事件上报，防止未捕获拒绝
          });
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
          sendResponse(id, res);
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

  // 唯一 stdin 行读取器：永不阻塞在任何单个回合上
  // Single stdin line reader: never awaits turn completion before reading subsequent control frames
  let buffer = '';
  let closed = false;

  const onData = (chunk) => {
    buffer += String(chunk);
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
      // 立即异步派发，不 await，保证 Gate 期间控制消息零阻塞
      void dispatch(parsed);
    }
  };

  const onEnd = () => {
    if (buffer.trim()) {
      const rest = buffer.trim();
      buffer = '';
      try {
        void dispatch(JSON.parse(rest));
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

  return { session, cleanup, writeLine };
}

// 仅作为主模块直接运行时挂载 stdio / Attach stdio only when invoked as main entrypoint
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

  process.stdin.on('end', () => {
    if (!exitScheduled) {
      exitScheduled = true;
      void server.session.stop('stdin_eof').finally(() => process.exit(0));
    }
  });
}
