// store and load: what later scripts of the session get back. Each script has a sandbox of its own, and nothing else of it
// is left for the next one.
const MAX_STORED_CHARS = 256 * 1024;

/** The field that stands for a function in the JSON of a value: its source. */
const SOURCE = "$function";

/** The JSON of each value by its key. */
const stored = new _Map(_Object_entries(_JSON_parse(bridge("stored"))));

/** The function with this source, which is an expression or a method of an object. */
function compileFunction(source, key) {
  const run = (text) => _eval(`${text}\n//# sourceURL=${_encodeURIComponent(key)}.stored.mjs`);
  try {
    return run(`(${source}\n)`);
  } catch {
    return _Object_values(run(`({${source}\n})`))[0];
  }
}

/** What JSON has no form for must not get lost without a word. */
function storable(key, value) {
  if (typeof value === "function") {
    const source = _String(value);
    try {
      compileFunction(source, key);
    } catch {
      throw new _TypeError(`store("${key}"): this function has no source to keep, because it is built in or bound`);
    }
    return { [SOURCE]: source };
  }
  if (value instanceof _Promise) throw new _TypeError(`store("${key}"): the value is a Promise, so await it first`);
  if (value instanceof _Map || value instanceof _Set) {
    throw new _TypeError(`store("${key}"): a Map or a Set does not fit into JSON, so store an array of its entries`);
  }
  return value;
}

/** Keeps a value for the scripts that follow. `undefined` forgets the key. */
function guestStore(key, value) {
  const name = _String(key);
  const text = _JSON_stringify(value, (_key, inner) => storable(name, inner));
  if (text === undefined) {
    stored.delete(name);
  } else {
    let size = name.length + text.length;
    for (const [other, kept] of stored) if (other !== name) size += other.length + kept.length;
    if (size > MAX_STORED_CHARS) {
      throw new _RangeError(
        `store("${name}"): the stored values would take ${size} characters, the limit is ${MAX_STORED_CHARS}. Write large data to a file, or forget a key with store(key, undefined)`,
      );
    }
    stored.set(name, text);
  }
  bridge("store", name, text);
}

/** A copy of the stored value, or `undefined` if there is none. */
function guestLoad(key) {
  const name = _String(key);
  if (!stored.has(name)) return undefined;
  return _JSON_parse(stored.get(name), (_key, inner) =>
    typeof inner?.[SOURCE] === "string" ? compileFunction(inner[SOURCE], name) : inner,
  );
}
