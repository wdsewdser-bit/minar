// console: each line goes to the host as text.
function cloneOmit(obj, omit) {
  const out = {};
  const keys = _Object_keys(obj);
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    if (omit[k] !== true) out[k] = obj[k];
  }
  return out;
}

function formatArg(val) {
  if (typeof val === "string") return val;
  if (
    val === null ||
    val === undefined ||
    typeof val === "number" ||
    typeof val === "boolean" ||
    typeof val === "bigint" ||
    typeof val === "symbol"
  ) {
    return _String(val);
  }
  if (val instanceof _Error) {
    return val.stack ? bridge("errorText", val.stack, val.message) : val.message || _String(val);
  }
  // Always the same copy of a result: one that contains itself has to end as a circle.
  const copies = new _Map();
  try {
    const s = _JSON_stringify(val, (_key, v) => {
      if (v === null || typeof v !== "object") return v;
      if (copies.has(v)) return copies.get(v);
      const omit = bridge("omitToolKeys", v);
      if (!omit) return v;
      const copy = cloneOmit(v, _JSON_parse(omit));
      copies.set(v, copy);
      return copy;
    });
    return s === undefined ? _String(val) : s;
  } catch {
    try {
      return _String(val);
    } catch {
      return "[Unformattable]";
    }
  }
}

function pushLog(level, args) {
  const parts = [];
  let wasResult = false;
  for (let i = 0; i < args.length; i++) {
    const val = args[i];
    // The text of a tool result has lines of its own, so nothing stands beside it.
    const result = val !== null && typeof val === "object" ? bridge("resultText", val) : "";
    if (i > 0) parts.push(result || wasResult ? "\n" : " ");
    parts.push(result || formatArg(val));
    wasResult = result !== "";
  }
  bridge("log", level, parts.join(""));
}

const capturedConsole = _Object_freeze({
  log: function log(...args) {
    pushLog("log", args);
  },
  info: function info(...args) {
    pushLog("info", args);
  },
  warn: function warn(...args) {
    pushLog("warn", args);
  },
  error: function error(...args) {
    pushLog("error", args);
  },
  debug: function debug(...args) {
    pushLog("debug", args);
  },
});
