// structuredClone, with the errors of the standard for what cannot be cloned.
const cloneError = (message = "Value could not be cloned") => errorNamed("DataCloneError", message, 25);

const NOT_CLONED = [
  _Symbol,
  _Promise,
  WeakMap,
  WeakSet,
  WeakRef,
  FinalizationRegistry,
  GuestURL,
  GuestURLSearchParams,
  GuestHash,
  GuestTextEncoder,
  GuestTextDecoder,
  GuestAbortController,
  GuestAbortSignal,
];

const VIEW_CLASSES = new _Map(
  [
    _DataView,
    _Uint8Array,
    Int8Array,
    Uint8ClampedArray,
    Int16Array,
    Uint16Array,
    Int32Array,
    Uint32Array,
    globalThis.Float16Array ?? Float32Array,
    Float32Array,
    Float64Array,
    BigInt64Array,
    BigUint64Array,
  ].map((Class) => [Class.name, Class]),
);

function guestStructuredClone(...args) {
  if (args.length === 0) {
    throw new _TypeError('The "value" argument must be specified');
  }
  const [value, options] = args;
  if (typeof options !== "object" && options !== undefined) {
    throw new _TypeError('The "options" argument must be of type object');
  }
  const transferred = new _Set();
  if (options?.transfer !== undefined) {
    for (const item of options.transfer) {
      if (!(item instanceof _ArrayBuffer)) {
        throw cloneError("Found invalid value in transferList.");
      }
      if (item.detached) {
        throw cloneError("An ArrayBuffer is detached and could not be cloned.");
      }
      if (transferred.has(item)) {
        throw cloneError("Transfer list contains duplicate ArrayBuffer");
      }
      transferred.add(item);
    }
  }

  const copies = new _Map();
  function keep(original, copy) {
    copies.set(original, copy);
    return copy;
  }
  function clone(item) {
    if (typeof item === "function" || typeof item === "symbol") throw cloneError();
    if (typeof item !== "object" || item === null) return item;
    if (copies.has(item)) return copies.get(item);
    if (NOT_CLONED.some((Class) => item instanceof Class)) throw cloneError();
    if (item instanceof _Date) return keep(item, new _Date(item.getTime()));
    if (item instanceof _RegExp) return keep(item, new _RegExp(item.source, item.flags));
    if ([_Boolean, _Number, _String, _BigInt].some((Class) => item instanceof Class)) {
      return keep(item, _Object(item.valueOf()));
    }
    if (item instanceof _Error) {
      const message = _Object_hasOwn(item, "message") ? `${item.message}` : undefined;
      const copy = keep(item, new (ERROR_CLASSES.get(`${item.name}`) ?? _Error)(message));
      copy.stack = item.stack;
      if (_Object_hasOwn(item, "cause")) {
        _Object.defineProperty(copy, "cause", { value: clone(item.cause), writable: true, configurable: true });
      }
      return copy;
    }
    if (item instanceof _SharedArrayBuffer) return item;
    if (item instanceof _ArrayBuffer) {
      if (item.detached) {
        throw cloneError("An ArrayBuffer is detached and could not be cloned.");
      }
      return keep(item, item.slice(0));
    }
    if (_ArrayBuffer.isView(item)) {
      const buffer = clone(item.buffer);
      // Node gives a Uint8Array for a Buffer; here it stays one.
      const Class = GuestBuffer.isBuffer(item) ? FastBuffer : VIEW_CLASSES.get(item[_Symbol.toStringTag]);
      return keep(item, new Class(buffer, item.byteOffset, item.length ?? item.byteLength));
    }
    if (item instanceof _Map) {
      const copy = keep(item, new _Map());
      for (const [key, inner] of [...item]) copy.set(clone(key), clone(inner));
      return copy;
    }
    if (item instanceof _Set) {
      const copy = keep(item, new _Set());
      for (const inner of [...item]) copy.add(clone(inner));
      return copy;
    }
    const copy = keep(item, _Array_isArray(item) ? new _Array(item.length) : {});
    for (const key of _Object_keys(item)) {
      const inner = clone(item[key]);
      if (key in copy)
        _Object.defineProperty(copy, key, { value: inner, writable: true, enumerable: true, configurable: true });
      else copy[key] = inner;
    }
    return copy;
  }

  const result = clone(value);
  for (const buffer of transferred) buffer.transfer();
  return result;
}
