// Answers of the host as values of the sandbox, and bytes as base64: the bridge carries only text, numbers and booleans.

/** What the host answers at once: the fields of the result, or its error as one of the sandbox. */
function ask(operation, ...args) {
  const answer = _JSON_parse(bridge(operation, ...args));
  if (!answer.ok) throw errorNamed(answer.name, answer.message, answer.code);
  return answer;
}

const textsOf = (values) => values.map((value) => `${value}`);

/** What may cross to the host of any argument. An object stays here: null stands for it, and is refused like it. */
const primitiveOf = (value) => (value === _Object(value) ? null : value);

const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_LOOKUP = new _Uint8Array(128);
for (let i = 0; i < B64_CHARS.length; i++) {
  B64_LOOKUP[B64_CHARS.charCodeAt(i)] = i;
}

function bytesToBase64(bytes) {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    // What is not there counts as 0.
    const n = (bytes[i] << 16) | (bytes[i + 1] << 8) | bytes[i + 2];
    out += B64_CHARS[n >>> 18] + B64_CHARS[(n >>> 12) & 63] + B64_CHARS[(n >>> 6) & 63] + B64_CHARS[n & 63];
  }
  const missing = (3 - (bytes.length % 3)) % 3;
  return missing === 0 ? out : out.slice(0, -missing) + "=".repeat(missing);
}

function base64ToBytes(b64) {
  const missing = b64.endsWith("==") ? 2 : b64.endsWith("=") ? 1 : 0;
  const bytes = new _Uint8Array((b64.length / 4) * 3 - missing);
  for (let i = 0, at = 0; i < b64.length; i += 4) {
    let n = 0;
    for (let j = i; j < i + 4; j++) n = (n << 6) | B64_LOOKUP[b64.charCodeAt(j)];
    // The bytes that "=" stands for lie behind the end, where nothing is stored.
    bytes[at++] = n >>> 16;
    bytes[at++] = n >>> 8;
    bytes[at++] = n;
  }
  return bytes;
}

const isAnyArrayBuffer = (value) => value instanceof _ArrayBuffer || value instanceof _SharedArrayBuffer;

/** The bytes of a view or of a buffer, not a copy of them. */
function viewToBytes(value) {
  if (_ArrayBuffer.isView(value)) return new _Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  if (isAnyArrayBuffer(value)) return new _Uint8Array(value);
  throw new _TypeError("Expected ArrayBuffer or ArrayBufferView");
}
