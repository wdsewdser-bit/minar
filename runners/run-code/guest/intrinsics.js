// What the sandbox keeps for itself before the script can change it: the bridge to the host, the originals of the
// built-ins, and the errors it throws.
const hostBridge = globalThis.__harnessBridge;
delete globalThis.__harnessBridge;

const _Error = Error;
const _TypeError = TypeError;
const _RangeError = RangeError;
const _Object = Object;
const _Object_freeze = Object.freeze;
const _Object_keys = Object.keys;
const _Object_values = Object.values;
const _Object_entries = Object.entries;
const _Object_hasOwn = Object.hasOwn;
const _Array = Array;
const _Array_isArray = Array.isArray;
const _JSON_parse = JSON.parse;
const _JSON_stringify = JSON.stringify;
const _Promise = Promise;
const _Set = Set;
const _Map = Map;
const _Symbol = Symbol;
const _ArrayBuffer = ArrayBuffer;
const _SharedArrayBuffer = SharedArrayBuffer;
const _DataView = DataView;
const _Uint8Array = Uint8Array;
const _Math_min = Math.min;
const _Math_max = Math.max;
const _Math_floor = Math.floor;
const _Math_trunc = Math.trunc;
const _Math_sign = Math.sign;
const _Number = Number;
const _Number_isInteger = Number.isInteger;
const _Number_isNaN = Number.isNaN;
const _BigInt = BigInt;
const _String = String;
const _Boolean = Boolean;
const _Date = Date;
const _RegExp = RegExp;
const _encodeURIComponent = encodeURIComponent;
// Under another name it runs its text among the globals, out of reach of what the setup keeps for itself.
// biome-ignore lint/security/noGlobalEval: a stored function is code of the script and gets no more than the sandbox has
const _eval = eval;

/** Asks the host. An error of the host must not get to the script: its constructor would lead out of the sandbox. */
function bridge(...args) {
  try {
    return hostBridge(...args);
  } catch (err) {
    throw new _Error(`run_code: ${err?.message}`);
  }
}

const ERROR_CLASSES = new _Map(
  [EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError].map((Class) => [Class.name, Class]),
);

/** An error of the class with this name, or a plain one that bears the name. */
function errorNamed(name, message, code) {
  const err = new (ERROR_CLASSES.get(name) ?? _Error)(message);
  if (err.name !== name) err.name = name;
  if (code !== undefined) err.code = code;
  return err;
}

function makeCodedError(code, message, detail) {
  const err = errorNamed(code, message, code);
  if (detail !== undefined) err.detail = detail;
  return err;
}
