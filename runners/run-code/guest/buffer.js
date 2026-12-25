// Buffer, after lib/buffer.js of node: the same arguments give the same value, or an error of the same name.

/** Checks a size, an offset or a length: a number from 0 to `max`, and a whole one unless told otherwise. */
function checkNumber(value, name, max, whole = true) {
  if (typeof value !== "number") {
    throw new _TypeError(`The "${name}" argument must be of type number`);
  }
  if (!(value >= 0 && value <= max) || (whole && !_Number_isInteger(value))) {
    throw new _RangeError(
      `The value of "${name}" is out of range. It must be ${whole ? "an integer " : ""}>= 0 and <= ${max}. Received ${value}`,
    );
  }
}

function checkBytes(value, name) {
  if (!(value instanceof _Uint8Array)) {
    throw new _TypeError(`The "${name}" argument must be an instance of Buffer or Uint8Array`);
  }
}

class FastBuffer extends _Uint8Array {
  toString(encoding, start, end) {
    const from = start > 0 ? _Math_trunc(start) : 0;
    const to = end === undefined ? this.length : _Math_min(_Math_trunc(end) || 0, this.length);
    if (from >= to) return "";
    const b64 = bytesToBase64(this.subarray(from, to));
    return ask("bufToString", b64, encoding === undefined ? undefined : `${encoding}`).value;
  }

  toLocaleString(...args) {
    return this.toString(...args);
  }

  toJSON() {
    return { type: "Buffer", data: _Array.from(this) };
  }

  slice(start, end) {
    return this.subarray(start, end);
  }

  write(text, offset, length, encoding) {
    let at = 0;
    let room = this.length;
    if (offset === undefined) {
      encoding = undefined;
    } else if (typeof offset === "string" && length === undefined) {
      encoding = offset;
    } else {
      checkNumber(offset, "offset", this.length);
      at = offset;
      room -= offset;
      if (typeof length === "string") {
        encoding = length;
      } else if (length !== undefined) {
        checkNumber(length, "length", this.length);
        room = _Math_min(room, length);
      }
    }
    if (typeof text !== "string") {
      throw new _TypeError('The "string" argument must be of type string');
    }
    const { written, b64 } = ask("bufWrite", text, room, encoding ? `${encoding}` : undefined);
    this.set(base64ToBytes(b64), at);
    return written;
  }

  fill(value, offset, end, encoding) {
    let from = offset;
    let to = end;
    let pattern;
    if (typeof value === "string") {
      if (from === undefined || typeof from === "string") {
        encoding = from;
        from = undefined;
      } else if (typeof to === "string") {
        encoding = to;
        to = undefined;
      }
      pattern = bytesOfText(value, encoding === undefined || encoding === null ? undefined : `${encoding}`);
    }
    if (from === undefined) {
      from = 0;
      to = this.length;
    } else {
      checkNumber(from, "offset", Infinity);
      if (to === undefined) to = this.length;
      else checkNumber(to, "end", this.length);
    }
    if (from >= to) return this;
    if (value === "") pattern = [0];
    pattern ??= _ArrayBuffer.isView(value) ? viewToBytes(value) : [value & 255];
    if (pattern.length === 0) {
      throw new _TypeError('The argument "value" is invalid: it has no bytes to fill with');
    }
    if (pattern.length === 1) return super.fill(pattern[0], from, to);
    for (let i = from; i < to; i++) this[i] = pattern[(i - from) % pattern.length];
    return this;
  }

  equals(other) {
    checkBytes(other, "otherBuffer");
    return this.length === other.length && GuestBuffer.compare(this, other) === 0;
  }

  compare(target, targetStart = 0, targetEnd = target?.length, sourceStart = 0, sourceEnd = this.length) {
    checkBytes(target, "target");
    checkNumber(targetStart, "targetStart", Infinity);
    checkNumber(targetEnd, "targetEnd", target.length);
    checkNumber(sourceStart, "sourceStart", Infinity);
    checkNumber(sourceEnd, "sourceEnd", this.length);
    return GuestBuffer.compare(this.subarray(sourceStart, sourceEnd), target.subarray(targetStart, targetEnd));
  }

  copy(target, targetStart = 0, sourceStart = 0, sourceEnd = this.length) {
    if (!_ArrayBuffer.isView(target)) {
      throw new _TypeError('The "target" argument must be an instance of Buffer or Uint8Array');
    }
    const [to, from, end] = [targetStart, sourceStart, sourceEnd].map((value) => _Math_floor(value) || 0);
    checkNumber(to, "targetStart", Infinity);
    checkNumber(from, "sourceStart", this.length);
    checkNumber(end, "sourceEnd", Infinity);
    const room = viewToBytes(target).subarray(to);
    const bytes = this.subarray(from, end).subarray(0, room.length);
    room.set(bytes);
    return bytes.length;
  }

  indexOf(value, byteOffset, encoding) {
    return findBytes(this, value, byteOffset, encoding, true);
  }

  lastIndexOf(value, byteOffset, encoding) {
    return findBytes(this, value, byteOffset, encoding, false);
  }

  includes(value, byteOffset, encoding) {
    return this.indexOf(value, byteOffset, encoding) !== -1;
  }
}

const asBuffer = (bytes) => new FastBuffer(bytes.buffer, bytes.byteOffset, bytes.byteLength);

/** The bytes of a text. An encoding that is no text counts as utf8. */
const bytesOfText = (text, encoding) =>
  base64ToBytes(ask("bufFromString", text, typeof encoding === "string" ? encoding : undefined).b64);

/** The first place of a value from an offset on, or the last one up to it; -1 when there is none. */
function findBytes(buffer, value, byteOffset, encoding, forwards) {
  if (typeof byteOffset === "string") {
    encoding = byteOffset;
    byteOffset = undefined;
  }
  let offset = _Math_trunc(+byteOffset);
  if (_Number_isNaN(offset)) offset = forwards ? 0 : buffer.length;
  if (offset < 0) offset += buffer.length;

  const unit = encoding === undefined ? "utf8" : `${encoding}`;
  let wanted;
  if (typeof value === "number") wanted = [value & 255];
  else if (typeof value === "string") wanted = bytesOfText(value, unit);
  else checkBytes(value, "value");
  wanted ??= value;

  if (wanted.length === 0) return _Math_min(_Math_max(offset, 0), buffer.length);
  // A text of 16-bit units begins only at an even place: from an odd start on that is the next one.
  const step = typeof value !== "number" && /^(ucs-?2|utf-?16le)$/i.test(unit) ? 2 : 1;
  const last = buffer.length - wanted.length;
  const start = forwards ? _Math_max(offset, 0) : _Math_min(offset, last);
  const odd = start % step;
  for (let at = forwards ? start + odd : start - odd; at >= 0 && at <= last; at += forwards ? step : -step) {
    let same = 0;
    while (same < wanted.length && buffer[at + same] === wanted[same]) same++;
    if (same === wanted.length) return at;
  }
  return -1;
}

/** The part of an ArrayBuffer that the caller names, not a copy of it. */
function viewOfArrayBuffer(buffer, byteOffset, length) {
  const offset = +byteOffset || 0;
  const rest = buffer.byteLength - offset;
  const size = length === undefined ? rest : _Math_max(+length || 0, 0);
  if (rest < 0 || size > rest) {
    throw new _RangeError(`"${rest < 0 ? "offset" : "length"}" is outside of buffer bounds`);
  }
  return new FastBuffer(buffer, offset, size);
}

function bufferOfList(list) {
  const buffer = new FastBuffer(_Math_max(list.length, 0));
  buffer.set(list);
  return buffer;
}

function bufferFrom(value, encodingOrOffset, length) {
  if (typeof value === "string") return asBuffer(bytesOfText(value, encodingOrOffset));
  if (typeof value === "object" && value !== null) {
    if (isAnyArrayBuffer(value)) return viewOfArrayBuffer(value, encodingOrOffset, length);
    const inner = value.valueOf?.();
    if (inner !== value && (typeof inner === "string" || (typeof inner === "object" && inner !== null))) {
      return bufferFrom(inner, encodingOrOffset, length);
    }
    if (value.length !== undefined || isAnyArrayBuffer(value.buffer)) {
      return bufferOfList(typeof value.length === "number" ? value : []);
    }
    if (value.type === "Buffer" && _Array_isArray(value.data)) return bufferOfList(value.data);
    const text = value[_Symbol.toPrimitive]?.("string");
    if (typeof text === "string") return bufferFrom(text, encodingOrOffset);
  }
  throw new _TypeError(
    "The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object",
  );
}

function bufferAlloc(size, fill, encoding) {
  checkNumber(size, "size", Infinity, false);
  const buffer = new FastBuffer(size);
  return fill === undefined || buffer.length === 0 ? buffer : buffer.fill(fill, 0, buffer.length, encoding);
}

const GuestBuffer = function Buffer(value, encodingOrOffset, length) {
  if (typeof value !== "number") return bufferFrom(value, encodingOrOffset, length);
  if (typeof encodingOrOffset === "string") {
    throw new _TypeError('The "string" argument must be of type string. Received type number');
  }
  return bufferAlloc(value);
};
_Object.setPrototypeOf(GuestBuffer, _Uint8Array);
GuestBuffer.prototype = FastBuffer.prototype;
_Object.assign(GuestBuffer, {
  from: bufferFrom,
  alloc: bufferAlloc,
  allocUnsafe: (size) => bufferAlloc(size),
  allocUnsafeSlow: (size) => bufferAlloc(size),
  isBuffer: (value) => value instanceof GuestBuffer,
  isEncoding: (encoding) => bridge("bufIsEncoding", primitiveOf(encoding)),

  byteLength(value, encoding) {
    if (typeof value === "string") return ask("bufByteLength", value, encoding && `${encoding}`).value;
    if (_ArrayBuffer.isView(value) || isAnyArrayBuffer(value)) return value.byteLength;
    throw new _TypeError('The "string" argument must be of type string or an instance of Buffer or ArrayBuffer');
  },

  concat(list, length) {
    if (!_Array_isArray(list)) {
      throw new _TypeError('The "list" argument must be an instance of Array');
    }
    if (list.length === 0) return new FastBuffer(0);
    if (length !== undefined) checkNumber(length, "length", Infinity);
    for (let i = 0; i < list.length; i++) checkBytes(list[i], `list[${i}]`);
    const size = length ?? list.reduce((sum, bytes) => sum + bytes.length, 0);
    const buffer = new FastBuffer(size);
    let used = 0;
    for (const bytes of list) {
      const part = bytes.subarray(0, size - used);
      buffer.set(part, used);
      used += part.length;
    }
    return buffer;
  },

  compare(a, b) {
    checkBytes(a, "buf1");
    checkBytes(b, "buf2");
    const shared = _Math_min(a.length, b.length);
    for (let i = 0; i < shared; i++) {
      if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1;
    }
    return _Math_sign(a.length - b.length);
  },
});

function defineMethod(name, value) {
  // Node has both spellings.
  for (const spelling of [name, name.replace("UInt", "Uint")]) {
    _Object.defineProperty(FastBuffer.prototype, spelling, { value, writable: true, configurable: true });
  }
}
defineMethod("constructor", GuestBuffer);

const checkPlace = (buffer, offset, size) => checkNumber(offset, "offset", buffer.length - size);

function checkValue(value, min, max) {
  if (value < min || value > max) {
    throw new _RangeError(
      `The value of "value" is out of range. It must be >= ${min} and <= ${max}. Received ${value}`,
    );
  }
}

function readInteger(buffer, offset, size, signed, littleEndian) {
  checkPlace(buffer, offset, size);
  let value = 0;
  for (let i = 0; i < size; i++) value = value * 256 + buffer[offset + (littleEndian ? size - 1 - i : i)];
  const limit = 2 ** (8 * size);
  return signed && value >= limit / 2 ? value - limit : value;
}

function writeInteger(buffer, value, offset, size, signed, littleEndian) {
  const limit = 2 ** (8 * size);
  const min = signed ? -limit / 2 : 0;
  checkValue(+value, min, min + limit - 1);
  checkPlace(buffer, offset, size);
  let rest = _Math_trunc(value) || 0;
  for (let i = 0; i < size; i++) {
    buffer[offset + (littleEndian ? i : size - 1 - i)] = rest;
    rest = _Math_floor(rest / 256);
  }
  return offset + size;
}

function checkSize(size) {
  checkNumber(size, "byteLength", 6);
  if (size === 0) throw new _RangeError('The value of "byteLength" is out of range. It must be >= 1 and <= 6');
}

for (const signed of [false, true]) {
  const kind = signed ? "Int" : "UInt";
  for (const littleEndian of [false, true]) {
    const order = littleEndian ? "LE" : "BE";
    for (const size of [1, 2, 4]) {
      const name = `${kind}${8 * size}${size === 1 ? "" : order}`;
      defineMethod(`read${name}`, function (offset = 0) {
        return readInteger(this, offset, size, signed, littleEndian);
      });
      defineMethod(`write${name}`, function (value, offset = 0) {
        return writeInteger(this, value, offset, size, signed, littleEndian);
      });
    }
    defineMethod(`read${kind}${order}`, function (offset, size) {
      checkSize(size);
      return readInteger(this, offset, size, signed, littleEndian);
    });
    defineMethod(`write${kind}${order}`, function (value, offset, size) {
      checkSize(size);
      return writeInteger(this, value, offset, size, signed, littleEndian);
    });
  }
}

// The numbers that DataView reads and writes: their name here, that in DataView, their size, and the lowest and the
// highest where it would wrap one that is outside.
for (const [name, type, size, min, max] of [
  ["Float", "Float32", 4],
  ["Double", "Float64", 8],
  ["BigInt64", "BigInt64", 8, -(2n ** 63n), 2n ** 63n - 1n],
  ["BigUInt64", "BigUint64", 8, 0n, 2n ** 64n - 1n],
]) {
  for (const littleEndian of [false, true]) {
    const order = littleEndian ? "LE" : "BE";
    const viewAt = (buffer, offset) => {
      checkPlace(buffer, offset, size);
      return new _DataView(buffer.buffer, buffer.byteOffset + offset);
    };
    defineMethod(`read${name}${order}`, function (offset = 0) {
      return viewAt(this, offset)[`get${type}`](0, littleEndian);
    });
    defineMethod(`write${name}${order}`, function (value, offset = 0) {
      if (min !== undefined) {
        checkValue(value, min, max);
        if (typeof value !== "bigint") throw new _TypeError('The "value" argument must be of type bigint');
      }
      viewAt(this, offset)[`set${type}`](0, value, littleEndian);
      return offset + size;
    });
  }
}

for (const size of [2, 4, 8]) {
  defineMethod(`swap${8 * size}`, function () {
    if (this.length % size !== 0) {
      throw new _RangeError(`Buffer size must be a multiple of ${8 * size}-bits`);
    }
    for (let i = 0; i < this.length; i += size) this.subarray(i, i + size).reverse();
    return this;
  });
}
