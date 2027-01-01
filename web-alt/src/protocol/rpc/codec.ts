import { errorText } from "../lib/errors.ts";

export const RPC_SUBPROTOCOL = "harness.rpc.v1";

export class RpcError extends Error {
  readonly code: number;
  readonly codeName: string;
  readonly method: string;

  constructor(code: number, codeName: string, method: string, message?: string) {
    super(message ?? `${method}: ${codeName} (${code})`);
    this.name = "RpcError";
    this.code = code;
    this.codeName = codeName;
    this.method = method;
  }

  /** The method is missing. Any other -32007 is a business error and must not disable it. */
  get isCapabilityUnsupported(): boolean {
    return this.code === -32601 || (this.code === -32007 && this.message === "CAPABILITY_UNSUPPORTED");
  }
}

/** The request was queued on the socket, but no reply confirmed the result. */
export class RpcUnconfirmedError extends Error {
  readonly method: string;

  constructor(method: string, detail: string) {
    super(detail);
    this.name = "RpcUnconfirmedError";
    this.method = method;
  }
}

/** The text of a failed call with the method in front, for messages that do not say otherwise what failed. */
export const rpcErrorText = (err: unknown): string =>
  err instanceof RpcError ? `${err.method}: ${errorText(err)}` : errorText(err);

export function canonicalJson(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    return "[" + value.map(canonicalJson).join(",") + "]";
  }
  const obj = value as Record<string, unknown>;
  const keys = Object.keys(obj).sort();
  return (
    "{" +
    keys
      .filter((k) => obj[k] !== undefined)
      .map((k) => JSON.stringify(k) + ":" + canonicalJson(obj[k]))
      .join(",") +
    "}"
  );
}

export const DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES = 1024 * 1024;

export type GzipDecompressor = (bytes: Uint8Array, maxBytes: number) => Uint8Array | Promise<Uint8Array>;

let customGzipDecompressor: GzipDecompressor | null = null;

/**
 * Registers a native gzip decompressor for runtimes without WHATWG DecompressionStream
 * (for example NSH QuickJS using its built-in Rust `zlib` module). Pass `null` to reset.
 */
export function setGzipDecompressor(fn: GzipDecompressor | null): void {
  customGzipDecompressor = fn;
}

export function supportsGzipDecompression(): boolean {
  if (typeof TextDecoder !== "function") {
    return false;
  }
  if (customGzipDecompressor) {
    return true;
  }
  if (typeof globalThis.DecompressionStream !== "function") {
    return false;
  }
  try {
    new globalThis.DecompressionStream("gzip");
    return true;
  } catch {
    return false;
  }
}

async function toUint8Array(data: unknown): Promise<Uint8Array> {
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  if (data && typeof (data as { arrayBuffer?: () => Promise<ArrayBuffer> }).arrayBuffer === "function") {
    return new Uint8Array(await (data as { arrayBuffer: () => Promise<ArrayBuffer> }).arrayBuffer());
  }
  throw new Error("Unsupported binary WebSocket frame payload");
}

export async function decompressGzipFrame(data: unknown, maxBytes: number): Promise<string> {
  if (!supportsGzipDecompression()) {
    throw new Error("DecompressionStream(gzip) is not supported");
  }
  const bytes = await toUint8Array(data);
  if (customGzipDecompressor) {
    const decompressed = await customGzipDecompressor(bytes, maxBytes);
    if (decompressed.byteLength > maxBytes) {
      throw new Error(`Decompressed frame exceeds limit (${decompressed.byteLength} > ${maxBytes})`);
    }
    return new TextDecoder("utf-8", { fatal: true }).decode(decompressed);
  }
  const ds = new globalThis.DecompressionStream("gzip");
  const writer = ds.writable.getWriter();
  const readAll = async (): Promise<Uint8Array> => {
    const reader = ds.readable.getReader();
    const chunks: Uint8Array[] = [];
    let total = 0;
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (total > maxBytes) {
          await reader.cancel("Decompressed frame exceeds size limit").catch(() => {});
          throw new Error(`Decompressed frame exceeds limit (${total} > ${maxBytes})`);
        }
        chunks.push(value);
      }
    } finally {
      reader.releaseLock();
    }
    const out = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      out.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return out;
  };
  const readPromise = readAll();
  const writePromise = (async () => {
    await writer.write(bytes as unknown as BufferSource);
    await writer.close();
  })();
  writePromise.catch(() => {});
  const decompressed = await readPromise;
  await writePromise;
  return new TextDecoder("utf-8", { fatal: true }).decode(decompressed);
}
