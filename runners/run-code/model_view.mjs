// Pure model-view projection for PTC (P0b), mirroring crates/tools/src/model_view.rs.
// Fail-open on any unrecognized shape, error/timeout/cancel/truncated/lossy state,
// or hash/line mismatch.

const IV = new Uint32Array([
  0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
  0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
]);

const MSG_PERMUTATION = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

const BLOCK_LEN = 64;
const CHUNK_LEN = 1024;
const CHUNK_START = 1;
const CHUNK_END = 2;
const PARENT = 4;
const ROOT = 8;

function rotr32(x, n) {
  return (x >>> n) | (x << (32 - n));
}

function g(state, a, b, c, d, mx, my) {
  state[a] = (state[a] + state[b] + mx) >>> 0;
  state[d] = rotr32(state[d] ^ state[a], 16);
  state[c] = (state[c] + state[d]) >>> 0;
  state[b] = rotr32(state[b] ^ state[c], 12);
  state[a] = (state[a] + state[b] + my) >>> 0;
  state[d] = rotr32(state[d] ^ state[a], 8);
  state[c] = (state[c] + state[d]) >>> 0;
  state[b] = rotr32(state[b] ^ state[c], 7);
}

function roundFn(state, m) {
  g(state, 0, 4, 8, 12, m[0], m[1]);
  g(state, 1, 5, 9, 13, m[2], m[3]);
  g(state, 2, 6, 10, 14, m[4], m[5]);
  g(state, 3, 7, 11, 15, m[6], m[7]);
  g(state, 0, 5, 10, 15, m[8], m[9]);
  g(state, 1, 6, 11, 12, m[10], m[11]);
  g(state, 2, 7, 8, 13, m[12], m[13]);
  g(state, 3, 4, 9, 14, m[14], m[15]);
}

function compress(cv, blockWords, counter, blockLen, flags) {
  const state = new Uint32Array(16);
  state.set(cv.subarray(0, 8), 0);
  state.set(IV.subarray(0, 4), 8);
  state[12] = counter >>> 0;
  state[13] = Math.floor(counter / 0x100000000) >>> 0;
  state[14] = blockLen >>> 0;
  state[15] = flags >>> 0;

  let m = new Uint32Array(blockWords);
  roundFn(state, m);
  for (let r = 0; r < 6; r++) {
    const next = new Uint32Array(16);
    for (let i = 0; i < 16; i++) {
      next[i] = m[MSG_PERMUTATION[i]];
    }
    m = next;
    roundFn(state, m);
  }

  for (let i = 0; i < 8; i++) {
    state[i] ^= state[i + 8];
    state[i + 8] ^= cv[i];
  }
  return state;
}

function bytesToWords16(bytes, offset, len) {
  const words = new Uint32Array(16);
  for (let i = 0; i < len; i++) {
    words[i >>> 2] |= bytes[offset + i] << ((i & 3) * 8);
  }
  return words;
}

function wordsToHex32(words) {
  let hex = "";
  for (let i = 0; i < 8; i++) {
    const w = words[i];
    for (let b = 0; b < 4; b++) {
      hex += ((w >>> (b * 8)) & 0xff).toString(16).padStart(2, "0");
    }
  }
  return hex;
}

function makeOutput(inputCv, blockWords, counter, blockLen, flags) {
  return { inputCv, blockWords, counter, blockLen, flags };
}

function chainingValue(output) {
  return compress(
    output.inputCv,
    output.blockWords,
    output.counter,
    output.blockLen,
    output.flags,
  ).subarray(0, 8);
}

function parentOutput(leftCv, rightCv, flags) {
  const blockWords = new Uint32Array(16);
  blockWords.set(leftCv, 0);
  blockWords.set(rightCv, 8);
  return makeOutput(IV, blockWords, 0, BLOCK_LEN, PARENT | flags);
}

export function blake3Hex(input) {
  const bytes = input instanceof Uint8Array ? input : Buffer.from(String(input), "utf8");
  const cvStack = [];
  let chunkCounter = 0;
  let chunkCv = new Uint32Array(IV);
  let blocksCompressed = 0;
  let block = new Uint8Array(BLOCK_LEN);
  let blockLen = 0;

  function pushStack(cv) {
    cvStack.push(cv);
  }

  function addChunkChainingValue(newCv, totalChunks) {
    while ((totalChunks & 1) === 0) {
      newCv = chainingValue(parentOutput(cvStack.pop(), newCv, 0));
      totalChunks = Math.floor(totalChunks / 2);
    }
    pushStack(newCv);
  }

  let offset = 0;
  while (offset < bytes.length) {
    if (blocksCompressed * BLOCK_LEN + blockLen === CHUNK_LEN) {
      const words = bytesToWords16(block, 0, blockLen);
      const flags = (blocksCompressed === 0 ? CHUNK_START : 0) | CHUNK_END;
      const outCv = chainingValue(makeOutput(chunkCv, words, chunkCounter, blockLen, flags));
      chunkCounter += 1;
      addChunkChainingValue(outCv, chunkCounter);
      chunkCv = new Uint32Array(IV);
      blocksCompressed = 0;
      block.fill(0);
      blockLen = 0;
    }

    const want = BLOCK_LEN - blockLen;
    const take = Math.min(want, bytes.length - offset);
    block.set(bytes.subarray(offset, offset + take), blockLen);
    blockLen += take;
    offset += take;

    if (blockLen === BLOCK_LEN && offset < bytes.length && blocksCompressed * BLOCK_LEN + blockLen < CHUNK_LEN) {
      const words = bytesToWords16(block, 0, BLOCK_LEN);
      const flags = blocksCompressed === 0 ? CHUNK_START : 0;
      chunkCv = chainingValue(makeOutput(chunkCv, words, chunkCounter, BLOCK_LEN, flags));
      blocksCompressed += 1;
      block.fill(0);
      blockLen = 0;
    }
  }

  const finalWords = bytesToWords16(block, 0, blockLen);
  const finalFlags = (blocksCompressed === 0 ? CHUNK_START : 0) | CHUNK_END;
  let output = makeOutput(chunkCv, finalWords, chunkCounter, blockLen, finalFlags);

  while (cvStack.length > 0) {
    output = parentOutput(cvStack.pop(), chainingValue(output), 0);
  }

  const rootWords = compress(
    output.inputCv,
    output.blockWords,
    output.counter,
    output.blockLen,
    output.flags | ROOT,
  );
  return wordsToHex32(rootWords);
}

function isPlainObject(v) {
  return v !== null && typeof v === "object" && !Array.isArray(v);
}

function isNonNegSafeInt(v) {
  return typeof v === "number" && Number.isInteger(v) && v >= 0 && v <= Number.MAX_SAFE_INTEGER;
}

export function readBodyMatches(raw) {
  const content = raw.content;
  const numbered = raw.numbered_content;
  const start = raw.start_line;
  const end = raw.end_line;
  if (typeof content !== "string" || typeof numbered !== "string") {
    return false;
  }
  if (
    !isNonNegSafeInt(start) ||
    !isNonNegSafeInt(end) ||
    content.length === 0 ||
    numbered.length === 0 ||
    start === 0 ||
    end < start
  ) {
    return false;
  }
  const count = end - start + 1;
  const numberedLines = numbered.split("\n");
  let seen = 0;
  let pos = 0;
  while (pos < content.length) {
    const nlIdx = content.indexOf("\n", pos);
    let line;
    if (nlIdx === -1) {
      line = content.slice(pos);
      pos = content.length;
    } else {
      line = content.slice(pos, nlIdx);
      if (line.endsWith("\r")) {
        line = line.slice(0, -1);
      }
      pos = nlIdx + 1;
    }
    if (seen >= numberedLines.length) {
      return false;
    }
    const nlLine = numberedLines[seen];
    const sepIdx = nlLine.indexOf(": ");
    if (sepIdx === -1) {
      return false;
    }
    const number = nlLine.slice(0, sepIdx);
    const body = nlLine.slice(sepIdx + 2);
    if (number !== String(start + seen) || body !== line) {
      return false;
    }
    seen += 1;
  }
  return seen === count && seen === numberedLines.length;
}

export function combineStreams(stdout, stderr) {
  const out = stdout.replace(/[\r\n]+$/, "");
  const err = stderr.replace(/[\r\n]+$/, "");
  if (out.length === 0 && err.length === 0) return "";
  if (err.length === 0) return out;
  if (out.length === 0) return err;
  return out + "\n" + err;
}

const BASH_FALSE_FLAGS = [
  "compressed",
  "timed_out",
  "cancelled",
  "stdout_truncated",
  "stderr_truncated",
  "stdout_lossy",
  "stderr_lossy",
  "cleanup_incomplete",
];

export function bashOutputMatches(raw) {
  if (raw.status !== "succeeded") return false;
  if (typeof raw.exit_code !== "number" || !Number.isInteger(raw.exit_code) || raw.exit_code !== 0) {
    return false;
  }
  for (let i = 0; i < BASH_FALSE_FLAGS.length; i++) {
    if (raw[BASH_FALSE_FLAGS[i]] !== false) return false;
  }
  if (
    typeof raw.stdout !== "string" ||
    typeof raw.stderr !== "string" ||
    typeof raw.output !== "string"
  ) {
    return false;
  }
  const ref = raw.output_ref;
  if (!isPlainObject(ref)) return false;

  const combined = combineStreams(raw.stdout, raw.stderr);
  if (combined.length === 0) return false;

  const combinedBytes = Buffer.from(combined, "utf8");
  const expectedHash = blake3Hex(combinedBytes);
  if (
    ref.blake3 !== expectedHash ||
    ref.rev_short !== expectedHash.slice(0, 8) ||
    ref.bytes !== combinedBytes.length ||
    ref.media_type !== "text/plain; charset=utf-8"
  ) {
    return false;
  }

  if (!raw.output.startsWith(combined)) return false;
  let suffix = raw.output.slice(combined.length);
  if (raw.warnings !== undefined) {
    if (!Array.isArray(raw.warnings)) return false;
    for (let i = 0; i < raw.warnings.length; i++) {
      const w = raw.warnings[i];
      if (typeof w !== "string") return false;
      const seg = "\n[warning: " + w + "]";
      if (!suffix.startsWith(seg)) return false;
      suffix = suffix.slice(seg.length);
    }
  }
  return suffix.length === 0;
}

const GREP_MATCH_KEYS = new Set(["path", "line", "text", "rev_short", "before", "after"]);

function isContextLine(c) {
  return isPlainObject(c) && typeof c.line === "number" && (c.text === undefined || typeof c.text === "string");
}

function isCompactableGrepMatch(m) {
  if (!isPlainObject(m) || typeof m.path !== "string" || typeof m.line !== "number") return false;
  if (m.text !== undefined && typeof m.text !== "string") return false;
  if (m.rev_short !== undefined && typeof m.rev_short !== "string") return false;
  for (const k of Object.keys(m)) if (!GREP_MATCH_KEYS.has(k)) return false;
  for (const side of ["before", "after"]) {
    if (m[side] === undefined) continue;
    if (!Array.isArray(m[side]) || !m[side].every(isContextLine)) return false;
  }
  return true;
}

// h.grep 命中的紧凑文本：无上下文时一行 `path:line @rev: text`，有上下文时表头加逐行 `  N: text`，命中行用 > 标出。
// Compact text for one h.grep match; JS field access is unaffected (print-time view only).
export function compactGrepMatch(m) {
  if (!isCompactableGrepMatch(m)) return m;
  const head = m.path + ":" + m.line + (m.rev_short ? " @" + m.rev_short : "");
  const before = m.before || [];
  const after = m.after || [];
  if (before.length === 0 && after.length === 0) return head + ": " + (m.text ?? "");
  const row = (c, mark) => mark + c.line + ": " + (c.text ?? "");
  return [head, ...before.map((c) => row(c, " ")), row({ line: m.line, text: m.text }, ">"), ...after.map((c) => row(c, " "))].join("\n");
}

export function compactGrepResult(r) {
  if (!isPlainObject(r) || !Array.isArray(r.matches)) return r;
  const out = {};
  for (const k of Object.keys(r)) out[k] = k === "matches" ? r.matches.map(compactGrepMatch) : r[k];
  return out;
}

// Returns 0 (no projection), 1 (omit read content), 2 (omit bash stdout/stderr), or 3 (compact grep view).
export function getOmittedToolKeysKind(toolName, raw) {
  try {
    if (!isPlainObject(raw)) return 0;
    if (toolName === "h.grep" && Array.isArray(raw.matches)) return 3;
    if (toolName === "h.grep.match" && isCompactableGrepMatch(raw)) return 3;
    if ((toolName === "read" || toolName === "h.read") && readBodyMatches(raw)) {
      return 1;
    }
    if ((toolName === "bash" || toolName === "h.bash") && bashOutputMatches(raw)) {
      return 2;
    }
    return 0;
  } catch {
    return 0;
  }
}

export function projectToolResult(toolName, raw) {
  const kind = getOmittedToolKeysKind(toolName, raw);
  if (kind === 0) return raw;
  if (kind === 3) return toolName === "h.grep" ? compactGrepResult(raw) : compactGrepMatch(raw);
  const out = {};
  const keys = Object.keys(raw);
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    if (kind === 1 && k === "content") continue;
    if (kind === 2 && (k === "stdout" || k === "stderr")) continue;
    out[k] = raw[k];
  }
  return out;
}
