// What the sandbox keeps for itself before the script can change it: the bridge to the host, the originals of the
// built-ins, and the errors it throws.
const bridge = globalThis.__harnessBridge;
delete globalThis.__harnessBridge;

const _Error = Error;
const _TypeError = TypeError;
const _RangeError = RangeError;
const _SyntaxError = SyntaxError;
const _ReferenceError = ReferenceError;
const _URIError = URIError;
const _EvalError = EvalError;
const _Object = Object;
const _Object_freeze = Object.freeze;
const _Object_keys = Object.keys;
const _Object_getPrototypeOf = Object.getPrototypeOf;
const _Array = Array;
const _Array_isArray = Array.isArray;
const _JSON_parse = JSON.parse;
const _JSON_stringify = JSON.stringify;
const _Promise = Promise;
const _Set = Set;
const _Map = Map;
const _WeakMap = WeakMap;
const _WeakSet = WeakSet;
const _WeakRef = typeof WeakRef !== "undefined" ? WeakRef : undefined;
const _FinalizationRegistry = typeof FinalizationRegistry !== "undefined" ? FinalizationRegistry : undefined;
const _Date = Date;
const _RegExp = RegExp;
const _Symbol = Symbol;
const _ArrayBuffer = ArrayBuffer;
const _SharedArrayBuffer = typeof SharedArrayBuffer !== "undefined" ? SharedArrayBuffer : undefined;
const _DataView = DataView;
const _Uint8Array = Uint8Array;
const _Int8Array = Int8Array;
const _Uint8ClampedArray = Uint8ClampedArray;
const _Int16Array = Int16Array;
const _Uint16Array = Uint16Array;
const _Int32Array = Int32Array;
const _Uint32Array = Uint32Array;
const _Float32Array = Float32Array;
const _Float64Array = Float64Array;
const _BigInt64Array = typeof BigInt64Array !== "undefined" ? BigInt64Array : undefined;
const _BigUint64Array = typeof BigUint64Array !== "undefined" ? BigUint64Array : undefined;
const _Math_min = Math.min;
const _Math_max = Math.max;
const _Math_trunc = Math.trunc;
const _Number = Number;
const _Number_isFinite = Number.isFinite;
const _String = String;
const _Boolean = Boolean;

const callId = bridge("callId");

function makeCodedError(code, message, detailJson) {
  const err = new _Error(message);
  err.name = code;
  err.code = code;
  if (detailJson !== undefined) {
    err.detail = _JSON_parse(detailJson);
  }
  return err;
}

function makeRevokedError() {
  return makeCodedError("CALL_REVOKED", "call '" + callId + "' has finished or been cancelled; late IPC is forbidden");
}
