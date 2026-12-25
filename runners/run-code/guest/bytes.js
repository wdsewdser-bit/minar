// Answers of the host as values of the sandbox, and bytes as base64: the bridge carries only text.
function throwHostMappedError(info) {
  const msg = info && info.message ? info.message : "host operation failed";
  const name = info && info.name ? info.name : "Error";
  let err;
  if (name === "TypeError") err = new _TypeError(msg);
  else if (name === "RangeError") err = new _RangeError(msg);
  else if (name === "SyntaxError") err = new _SyntaxError(msg);
  else if (name === "ReferenceError") err = new _ReferenceError(msg);
  else if (name === "URIError") err = new _URIError(msg);
  else {
    err = new _Error(msg);
    err.name = name;
  }
  if (info && info.code !== undefined) {
    err.code = info.code;
  }
  throw err;
}

function unwrapBridgeJson(rawJson) {
  const parsed = _JSON_parse(rawJson);
  if (!parsed || !parsed.ok) {
    throwHostMappedError(parsed);
  }
  return parsed;
}

const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_LOOKUP = new _Uint8Array(256);
B64_LOOKUP.fill(255);
for (let i = 0; i < B64_CHARS.length; i++) {
  B64_LOOKUP[B64_CHARS.charCodeAt(i)] = i;
}

function bytesToBase64(u8) {
  const len = u8.length;
  if (len === 0) return "";
  let out = "";
  let i = 0;
  for (; i + 2 < len; i += 3) {
    const n = (u8[i] << 16) | (u8[i + 1] << 8) | u8[i + 2];
    out += B64_CHARS[(n >>> 18) & 63] + B64_CHARS[(n >>> 12) & 63] + B64_CHARS[(n >>> 6) & 63] + B64_CHARS[n & 63];
  }
  if (i < len) {
    const rem = len - i;
    if (rem === 1) {
      const n = u8[i];
      out += B64_CHARS[(n >>> 2) & 63] + B64_CHARS[(n << 4) & 63] + "==";
    } else {
      const n = (u8[i] << 8) | u8[i + 1];
      out += B64_CHARS[(n >>> 10) & 63] + B64_CHARS[(n >>> 4) & 63] + B64_CHARS[(n << 2) & 63] + "=";
    }
  }
  return out;
}

function base64ToBytes(b64) {
  const len = b64.length;
  if (len === 0) return new _Uint8Array(0);
  let pad = 0;
  if (b64[len - 1] === "=") pad++;
  if (len > 1 && b64[len - 2] === "=") pad++;
  const outLen = ((len * 3) >> 2) - pad;
  const out = new _Uint8Array(outLen);
  let j = 0;
  for (let i = 0; i < len; i += 4) {
    const c0 = B64_LOOKUP[b64.charCodeAt(i)];
    const c1 = B64_LOOKUP[b64.charCodeAt(i + 1)];
    const c2 = B64_LOOKUP[b64.charCodeAt(i + 2)];
    const c3 = B64_LOOKUP[b64.charCodeAt(i + 3)];
    const n = (c0 << 18) | (c1 << 12) | ((c2 === 255 ? 0 : c2) << 6) | (c3 === 255 ? 0 : c3);
    out[j++] = (n >>> 16) & 0xff;
    if (j < outLen) out[j++] = (n >>> 8) & 0xff;
    if (j < outLen) out[j++] = n & 0xff;
  }
  return out;
}

function viewToBytes(viewOrBuf) {
  if (viewOrBuf instanceof _Uint8Array) {
    return viewOrBuf;
  }
  if (_ArrayBuffer.isView(viewOrBuf)) {
    return new _Uint8Array(viewOrBuf.buffer, viewOrBuf.byteOffset, viewOrBuf.byteLength);
  }
  if (viewOrBuf instanceof _ArrayBuffer || (_SharedArrayBuffer && viewOrBuf instanceof _SharedArrayBuffer)) {
    return new _Uint8Array(viewOrBuf);
  }
  throw new _TypeError("Expected ArrayBuffer or ArrayBufferView");
}
