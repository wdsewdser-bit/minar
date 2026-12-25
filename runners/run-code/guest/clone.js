// structuredClone, with the errors of the standard for what cannot be cloned.
function makeDataCloneError(message) {
  const err = new _Error(message || "Value could not be cloned");
  err.name = "DataCloneError";
  err.code = 25;
  return err;
}

function guestStructuredClone(value, options) {
  if (options !== undefined && options !== null && typeof options !== "object") {
    throw new _TypeError('The "options" argument must be of type object');
  }
  const transferSet = new _Set();
  if (options && options.transfer !== undefined) {
    const tr = options.transfer;
    if (!tr || typeof tr[_Symbol.iterator] !== "function") {
      throw new _TypeError("transfer option must be iterable");
    }
    for (const item of tr) {
      if (!(item instanceof _ArrayBuffer)) {
        throw makeDataCloneError("Found invalid value in transferList.");
      }
      if (item.detached) {
        throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
      }
      if (transferSet.has(item)) {
        throw makeDataCloneError("Transfer list contains duplicate ArrayBuffer");
      }
      if (typeof item.transfer !== "function") {
        throw makeDataCloneError("ArrayBuffer transfer is not supported");
      }
      transferSet.add(item);
    }
  }

  const seen = new _Map();
  function clone(val) {
    if (val === null || val === undefined) return val;
    const t = typeof val;
    if (t === "boolean" || t === "number" || t === "string" || t === "bigint") {
      return val;
    }
    if (t === "function" || t === "symbol") {
      throw makeDataCloneError("Value could not be cloned");
    }
    if (seen.has(val)) return seen.get(val);
    if (
      val instanceof _Promise ||
      val instanceof _WeakMap ||
      val instanceof _WeakSet ||
      (_WeakRef && val instanceof _WeakRef) ||
      (_FinalizationRegistry && val instanceof _FinalizationRegistry) ||
      val instanceof GuestURL ||
      val instanceof GuestURLSearchParams ||
      val instanceof GuestHash ||
      val instanceof GuestHmac ||
      val instanceof GuestTextEncoder ||
      val instanceof GuestTextDecoder ||
      val instanceof GuestAbortController ||
      val instanceof GuestAbortSignal
    ) {
      throw makeDataCloneError("Value could not be cloned");
    }
    if (val instanceof _Date) {
      const d = new _Date(val.getTime());
      seen.set(val, d);
      return d;
    }
    if (val instanceof _RegExp) {
      const r = new _RegExp(val.source, val.flags);
      seen.set(val, r);
      return r;
    }
    if (val instanceof _Error) {
      let e;
      if (val instanceof _TypeError) e = new _TypeError(val.message);
      else if (val instanceof _RangeError) e = new _RangeError(val.message);
      else if (val instanceof _SyntaxError) e = new _SyntaxError(val.message);
      else if (val instanceof _ReferenceError) e = new _ReferenceError(val.message);
      else if (val instanceof _URIError) e = new _URIError(val.message);
      else if (val instanceof _EvalError) e = new _EvalError(val.message);
      else e = new _Error(val.message);
      e.name = val.name;
      seen.set(val, e);
      return e;
    }
    if (val instanceof _ArrayBuffer) {
      if (val.detached) {
        throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
      }
      const ab = val.slice(0);
      seen.set(val, ab);
      return ab;
    }
    if (_SharedArrayBuffer && val instanceof _SharedArrayBuffer) {
      seen.set(val, val);
      return val;
    }
    if (_ArrayBuffer.isView(val)) {
      if (val.buffer?.detached) {
        throw makeDataCloneError("An ArrayBuffer is detached and could not be cloned.");
      }
      const clonedBuf = clone(val.buffer);
      let view;
      if (val instanceof GuestBuffer) {
        view = new GuestBuffer(clonedBuf, val.byteOffset, val.byteLength);
      } else if (val instanceof _DataView) {
        view = new _DataView(clonedBuf, val.byteOffset, val.byteLength);
      } else if (val instanceof _Uint8Array) {
        view = new _Uint8Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Int8Array) {
        view = new _Int8Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Uint8ClampedArray) {
        view = new _Uint8ClampedArray(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Int16Array) {
        view = new _Int16Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Uint16Array) {
        view = new _Uint16Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Int32Array) {
        view = new _Int32Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Uint32Array) {
        view = new _Uint32Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Float32Array) {
        view = new _Float32Array(clonedBuf, val.byteOffset, val.length);
      } else if (val instanceof _Float64Array) {
        view = new _Float64Array(clonedBuf, val.byteOffset, val.length);
      } else if (_BigInt64Array && val instanceof _BigInt64Array) {
        view = new _BigInt64Array(clonedBuf, val.byteOffset, val.length);
      } else if (_BigUint64Array && val instanceof _BigUint64Array) {
        view = new _BigUint64Array(clonedBuf, val.byteOffset, val.length);
      } else {
        view = new _Uint8Array(clonedBuf, val.byteOffset, val.byteLength);
      }
      seen.set(val, view);
      return view;
    }
    if (val instanceof _Map) {
      const m = new _Map();
      seen.set(val, m);
      val.forEach((v, k) => {
        m.set(clone(k), clone(v));
      });
      return m;
    }
    if (val instanceof _Set) {
      const s = new _Set();
      seen.set(val, s);
      val.forEach((v) => {
        s.add(clone(v));
      });
      return s;
    }
    if (_Array_isArray(val)) {
      const arr = new _Array(val.length);
      seen.set(val, arr);
      for (let i = 0; i < val.length; i++) {
        if (i in val) arr[i] = clone(val[i]);
      }
      return arr;
    }
    const proto = _Object_getPrototypeOf(val);
    const out = proto === null ? _Object.create(null) : {};
    seen.set(val, out);
    const keys = _Object_keys(val);
    for (let i = 0; i < keys.length; i++) {
      out[keys[i]] = clone(val[keys[i]]);
    }
    return out;
  }

  const result = clone(value);
  for (const ab of transferSet) {
    if (!ab.detached) {
      ab.transfer();
    }
  }
  return result;
}
