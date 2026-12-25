// Buffer.
class GuestBuffer extends _Uint8Array {
  constructor(...args) {
    if (typeof args[0] === "string") {
      const res = unwrapBridgeJson(bridge("bufFromString", args[0], args[1] === undefined ? "utf8" : _String(args[1])));
      const u8 = base64ToBytes(res.b64);
      super(u8.buffer, u8.byteOffset, u8.byteLength);
    } else {
      super(...args);
    }
  }

  static isBuffer(obj) {
    return obj instanceof GuestBuffer;
  }

  static isEncoding(encoding) {
    return typeof encoding === "string" && _Boolean(bridge("bufIsEncoding", encoding));
  }

  static byteLength(value, encoding) {
    if (typeof value === "string") {
      const res = unwrapBridgeJson(bridge("bufByteLength", value, encoding === undefined ? "utf8" : _String(encoding)));
      return res.value;
    }
    if (
      _ArrayBuffer.isView(value) ||
      value instanceof _ArrayBuffer ||
      (_SharedArrayBuffer && value instanceof _SharedArrayBuffer)
    ) {
      return value.byteLength;
    }
    throw new _TypeError('The "string" argument must be of type string or an instance of Buffer or ArrayBuffer');
  }

  static from(value, encodingOrOffset, length) {
    if (typeof value === "string") {
      const enc = encodingOrOffset === undefined ? "utf8" : _String(encodingOrOffset);
      const res = unwrapBridgeJson(bridge("bufFromString", value, enc));
      const u8 = base64ToBytes(res.b64);
      return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
    }
    if (value instanceof _ArrayBuffer || (_SharedArrayBuffer && value instanceof _SharedArrayBuffer)) {
      if (length !== undefined) {
        return new GuestBuffer(value, encodingOrOffset, length);
      }
      if (encodingOrOffset !== undefined) {
        return new GuestBuffer(value, encodingOrOffset);
      }
      return new GuestBuffer(value);
    }
    if (value instanceof _Uint8Array) {
      const copy = new _Uint8Array(value.length);
      copy.set(value);
      return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
    }
    if (_ArrayBuffer.isView(value)) {
      if (value instanceof _DataView) {
        return new GuestBuffer(0);
      }
      const copy = new _Uint8Array(value);
      return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
    }
    if (value && typeof value === "object" && value.type === "Buffer" && _Array_isArray(value.data)) {
      const copy = new _Uint8Array(value.data);
      return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
    }
    if (
      value !== null &&
      typeof value === "object" &&
      (typeof value.length === "number" || typeof value[_Symbol.iterator] === "function")
    ) {
      const copy = _Uint8Array.from(value);
      return new GuestBuffer(copy.buffer, copy.byteOffset, copy.byteLength);
    }
    throw new _TypeError("The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array");
  }

  static alloc(size, fill, encoding) {
    const n = _Number(size);
    if (!_Number_isFinite(n) || n < 0) {
      throw new _RangeError('The value of "size" is out of range');
    }
    const buf = new GuestBuffer(_Math_trunc(n));
    if (fill !== undefined && buf.length > 0) {
      buf.fill(fill, 0, buf.length, encoding);
    }
    return buf;
  }

  static allocUnsafe(size) {
    return GuestBuffer.alloc(size);
  }

  static allocUnsafeSlow(size) {
    return GuestBuffer.alloc(size);
  }

  static concat(list, totalLength) {
    if (!_Array_isArray(list)) {
      throw new _TypeError('The "list" argument must be an instance of Array');
    }
    if (list.length === 0) return GuestBuffer.alloc(0);
    let len = 0;
    const views = [];
    for (let i = 0; i < list.length; i++) {
      const item = list[i];
      if (!(item instanceof _Uint8Array)) {
        throw new _TypeError('The "list[' + i + ']" argument must be an instance of Buffer or Uint8Array');
      }
      views.push(item);
      len += item.length;
    }
    if (totalLength !== undefined) {
      len = _Math_max(0, _Math_trunc(_Number(totalLength)));
    }
    const out = GuestBuffer.alloc(len);
    let offset = 0;
    for (let i = 0; i < views.length && offset < len; i++) {
      const item = views[i];
      const copyLen = _Math_min(item.length, len - offset);
      out.set(copyLen < item.length ? item.subarray(0, copyLen) : item, offset);
      offset += copyLen;
    }
    return out;
  }

  static compare(buf1, buf2) {
    if (!(buf1 instanceof _Uint8Array) || !(buf2 instanceof _Uint8Array)) {
      throw new _TypeError('The "buf1", "buf2" arguments must be an instance of Buffer or Uint8Array');
    }
    const minLen = _Math_min(buf1.length, buf2.length);
    for (let i = 0; i < minLen; i++) {
      if (buf1[i] !== buf2[i]) return buf1[i] < buf2[i] ? -1 : 1;
    }
    return buf1.length === buf2.length ? 0 : buf1.length < buf2.length ? -1 : 1;
  }

  toString(encoding = "utf8", start = 0, end = this.length) {
    const len = this.length;
    let s = start === undefined ? 0 : _Math_trunc(_Number(start));
    let e = end === undefined ? len : _Math_trunc(_Number(end));
    if (s < 0) s = _Math_max(0, len + s);
    if (e < 0) e = _Math_max(0, len + e);
    s = _Math_min(s, len);
    e = _Math_min(e, len);
    if (s >= e) return "";
    const b64 = bytesToBase64(this.subarray(s, e));
    const res = unwrapBridgeJson(bridge("bufToString", b64, encoding === undefined ? "utf8" : _String(encoding)));
    return res.value;
  }

  write(str, offset, length, encoding) {
    if (typeof str !== "string") {
      throw new _TypeError("Argument must be a string");
    }
    let off = 0;
    let maxLen = this.length;
    let enc = "utf8";
    if (typeof offset === "string") {
      enc = offset;
    } else if (offset !== undefined) {
      off = _Math_trunc(_Number(offset));
      if (typeof length === "string") {
        enc = length;
        maxLen = this.length - off;
      } else if (length !== undefined) {
        maxLen = _Math_trunc(_Number(length));
        if (encoding !== undefined) enc = _String(encoding);
      } else {
        maxLen = this.length - off;
      }
    }
    if (off < 0 || off > this.length) {
      throw new _RangeError("Attempt to write outside buffer bounds");
    }
    const avail = _Math_max(0, _Math_min(maxLen, this.length - off));
    if (avail === 0) return 0;
    const res = unwrapBridgeJson(bridge("bufWrite", str, avail, enc));
    if (res.written > 0) {
      const src = base64ToBytes(res.b64);
      this.set(src, off);
    }
    return res.written;
  }

  toJSON() {
    return { type: "Buffer", data: _Array.from(this) };
  }

  slice(start, end) {
    return this.subarray(start, end);
  }

  equals(other) {
    if (!(other instanceof _Uint8Array)) {
      throw new _TypeError('The "otherBuffer" argument must be an instance of Buffer or Uint8Array');
    }
    if (this.length !== other.length) return false;
    for (let i = 0; i < this.length; i++) {
      if (this[i] !== other[i]) return false;
    }
    return true;
  }

  compare(target, targetStart = 0, targetEnd = target?.length, sourceStart = 0, sourceEnd = this.length) {
    if (!(target instanceof _Uint8Array)) {
      throw new _TypeError('The "target" argument must be an instance of Buffer or Uint8Array');
    }
    const a = this.subarray(sourceStart, sourceEnd);
    const b = target.subarray(targetStart, targetEnd);
    return GuestBuffer.compare(a, b);
  }

  copy(target, targetStart = 0, sourceStart = 0, sourceEnd = this.length) {
    if (!(target instanceof _Uint8Array)) {
      throw new _TypeError('The "target" argument must be an instance of Buffer or Uint8Array');
    }
    const sStart = _Math_max(0, _Math_trunc(_Number(sourceStart)));
    const sEnd = _Math_min(this.length, _Math_trunc(_Number(sourceEnd)));
    const tStart = _Math_max(0, _Math_trunc(_Number(targetStart)));
    if (sStart >= sEnd || tStart >= target.length) return 0;
    const n = _Math_min(sEnd - sStart, target.length - tStart);
    target.set(this.subarray(sStart, sStart + n), tStart);
    return n;
  }

  fill(value, offset = 0, end = this.length, encoding = "utf8") {
    if (typeof offset === "string") {
      encoding = offset;
      offset = 0;
      end = this.length;
    } else if (typeof end === "string") {
      encoding = end;
      end = this.length;
    }
    const start = _Math_max(0, _Math_trunc(_Number(offset)));
    const stop = _Math_min(this.length, _Math_trunc(_Number(end)));
    if (start >= stop) return this;
    if (typeof value === "number") {
      super.fill(value & 0xff, start, stop);
      return this;
    }
    let pattern;
    if (typeof value === "string") {
      pattern = GuestBuffer.from(value, encoding);
    } else if (value instanceof _Uint8Array) {
      pattern = value;
    } else {
      super.fill(_Number(value) & 0xff, start, stop);
      return this;
    }
    if (pattern.length === 0) {
      super.fill(0, start, stop);
      return this;
    }
    if (pattern.length === 1) {
      super.fill(pattern[0], start, stop);
      return this;
    }
    for (let i = start; i < stop; i++) {
      this[i] = pattern[(i - start) % pattern.length];
    }
    return this;
  }

  indexOf(value, byteOffset = 0, encoding = "utf8") {
    if (typeof byteOffset === "string") {
      encoding = byteOffset;
      byteOffset = 0;
    }
    let start = _Math_trunc(_Number(byteOffset)) || 0;
    if (start < 0) start = _Math_max(0, this.length + start);
    if (typeof value === "number") {
      return super.indexOf(value & 0xff, start);
    }
    const needle = typeof value === "string" ? GuestBuffer.from(value, encoding) : viewToBytes(value);
    if (needle.length === 0) return _Math_min(start, this.length);
    outer: for (let i = start; i <= this.length - needle.length; i++) {
      for (let j = 0; j < needle.length; j++) {
        if (this[i + j] !== needle[j]) continue outer;
      }
      return i;
    }
    return -1;
  }

  includes(value, byteOffset = 0, encoding = "utf8") {
    return this.indexOf(value, byteOffset, encoding) !== -1;
  }
}

// The numbers of a Buffer: their name here, that in DataView, and their size in bytes.
const BUFFER_NUMBERS = [
  ["UInt8", "Uint8", 1],
  ["Int8", "Int8", 1],
  ["UInt16", "Uint16", 2],
  ["Int16", "Int16", 2],
  ["UInt32", "Uint32", 4],
  ["Int32", "Int32", 4],
  ["Float", "Float32", 4],
  ["Double", "Float64", 8],
  ["BigUInt64", "BigUint64", 8],
  ["BigInt64", "BigInt64", 8],
];
const dataViewOf = (buffer) => new _DataView(buffer.buffer, buffer.byteOffset, buffer.byteLength);
for (const [kind, type, size] of BUFFER_NUMBERS) {
  for (const order of size === 1 ? [""] : ["BE", "LE"]) {
    const [get, set, littleEndian] = ["get" + type, "set" + type, order === "LE"];
    const methods = {
      ["read" + kind + order](offset = 0) {
        return dataViewOf(this)[get](offset, littleEndian);
      },
      ["write" + kind + order](value, offset = 0) {
        dataViewOf(this)[set](offset, value, littleEndian);
        return offset + size;
      },
    };
    for (const name of _Object_keys(methods)) {
      const method = { value: methods[name], writable: true, configurable: true };
      _Object.defineProperty(GuestBuffer.prototype, name, method);
      // Node has both spellings.
      _Object.defineProperty(GuestBuffer.prototype, name.replace("UInt", "Uint"), method);
    }
  }
}
