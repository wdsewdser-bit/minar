// URL and URLSearchParams. The host keeps them; the sandbox has their handles.
const HELD = _Symbol("held by the host");

/** Arguments of which the second is optional: undefined is as good as none. */
const optionalSecond = (args) => textsOf(args[1] === undefined ? args.slice(0, 1) : args);

/** What a list of names and values is made from: a text to parse, or pairs of texts. */
function paramsInit(init) {
  if (init === undefined || init === null) return [];
  if (init !== _Object(init)) return `${init}`;
  if (init[_Symbol.iterator] === undefined) return _Object_keys(init).map((name) => [name, `${init[name]}`]);
  return _Array.from(init, (pair) => {
    const texts = pair === _Object(pair) && pair[_Symbol.iterator] ? textsOf([...pair]) : [];
    if (texts.length !== 2) throw new _TypeError("Each query pair must be an iterable [name, value] tuple");
    return texts;
  });
}

const GuestURLSearchParams = class URLSearchParams {
  #id;

  constructor(init, id) {
    this.#id = init === HELD ? id : ask("paramsNew", _JSON_stringify(paramsInit(init))).id;
  }

  get size() {
    return ask("urlGet", this.#id, "size").value;
  }
  append(...args) {
    ask("paramsChange", this.#id, "append", ...textsOf(args));
  }
  delete(...args) {
    ask("paramsChange", this.#id, "delete", ...optionalSecond(args));
  }
  set(...args) {
    ask("paramsChange", this.#id, "set", ...textsOf(args));
  }
  sort() {
    ask("paramsChange", this.#id, "sort");
  }
  get(...args) {
    return ask("paramsRead", this.#id, "get", ...textsOf(args)).value;
  }
  getAll(...args) {
    return ask("paramsRead", this.#id, "getAll", ...textsOf(args)).value;
  }
  has(...args) {
    return ask("paramsRead", this.#id, "has", ...optionalSecond(args)).value;
  }
  toString() {
    return ask("paramsRead", this.#id, "toString").value;
  }
  // One pair at a time: what the script changes meanwhile counts, as in node.
  *entries() {
    for (let i = 0; ; i++) {
      const { value } = ask("paramsEntry", this.#id, i);
      if (!value) return;
      yield value;
    }
  }
  *keys() {
    for (const [name] of this.entries()) yield name;
  }
  *values() {
    for (const [, value] of this.entries()) yield value;
  }
  forEach(callback, thisArg) {
    if (typeof callback !== "function") {
      throw new _TypeError('The "callback" argument must be of type function');
    }
    for (const [name, value] of this.entries()) callback.call(thisArg, value, name, this);
  }
  [_Symbol.iterator]() {
    return this.entries();
  }
};

const GuestURL = class URL {
  #id;
  #searchParams;

  constructor(...args) {
    const { id, paramsId } = args[0] === HELD ? args[1] : ask("urlNew", ...optionalSecond(args));
    this.#id = id;
    this.#searchParams = new GuestURLSearchParams(HELD, paramsId);
  }

  static canParse(...args) {
    return ask("urlCanParse", ...optionalSecond(args)).value;
  }
  static parse(...args) {
    const url = ask("urlParse", ...optionalSecond(args));
    return url.id ? new GuestURL(HELD, url) : null;
  }

  static {
    const parts = ["protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "hash"];
    for (const name of ["href", "origin", ...parts]) {
      _Object.defineProperty(this.prototype, name, {
        get() {
          return ask("urlGet", this.#id, name).value;
        },
        set:
          name === "origin"
            ? undefined
            : function set(value) {
                ask("urlSet", this.#id, name, `${value}`);
              },
        enumerable: true,
        configurable: true,
      });
    }
  }

  get searchParams() {
    return this.#searchParams;
  }
  toString() {
    return this.href;
  }
  toJSON() {
    return this.href;
  }
};
