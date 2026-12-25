// URL and URLSearchParams.
const USP_INTERNAL = _Symbol("uspInternal");
class GuestURLSearchParams {
  constructor(init, internalToken) {
    if (init === USP_INTERNAL) {
      this._id = internalToken;
      return;
    }
    let kind = "empty";
    let payload = null;
    if (init !== undefined) {
      if (init instanceof GuestURLSearchParams) {
        kind = "string";
        payload = init.toString();
      } else if (typeof init === "string") {
        kind = "string";
        payload = init;
      } else if (
        _Array_isArray(init) ||
        (init && typeof init === "object" && typeof init[_Symbol.iterator] === "function")
      ) {
        kind = "entries";
        payload = _Array.from(init, (pair) => {
          if (!_Array_isArray(pair) && (!pair || typeof pair[_Symbol.iterator] !== "function")) {
            throw new _TypeError("Failed to construct 'URLSearchParams': Each pair must be iterable");
          }
          const arr = _Array.from(pair);
          if (arr.length !== 2) {
            throw new _TypeError("Failed to construct 'URLSearchParams': Each pair must have 2 elements");
          }
          return [_String(arr[0]), _String(arr[1])];
        });
      } else if (init && typeof init === "object") {
        kind = "record";
        const rec = {};
        const keys = _Object_keys(init);
        for (let i = 0; i < keys.length; i++) {
          rec[keys[i]] = _String(init[keys[i]]);
        }
        payload = rec;
      } else {
        kind = "string";
        payload = _String(init);
      }
    }
    const res = unwrapBridgeJson(bridge("uspNew", kind, payload === null ? "" : _JSON_stringify(payload)));
    this._id = res.id;
  }

  get size() {
    return unwrapBridgeJson(bridge("uspOp", this._id, "__size__", "[]")).value;
  }
  append(name, value) {
    unwrapBridgeJson(bridge("uspOp", this._id, "append", _JSON_stringify([_String(name), _String(value)])));
  }
  delete(name, value) {
    const args = value === undefined ? [_String(name)] : [_String(name), _String(value)];
    unwrapBridgeJson(bridge("uspOp", this._id, "delete", _JSON_stringify(args)));
  }
  get(name) {
    return unwrapBridgeJson(bridge("uspOp", this._id, "get", _JSON_stringify([_String(name)]))).value;
  }
  getAll(name) {
    return unwrapBridgeJson(bridge("uspOp", this._id, "getAll", _JSON_stringify([_String(name)]))).value;
  }
  has(name, value) {
    const args = value === undefined ? [_String(name)] : [_String(name), _String(value)];
    return unwrapBridgeJson(bridge("uspOp", this._id, "has", _JSON_stringify(args))).value;
  }
  set(name, value) {
    unwrapBridgeJson(bridge("uspOp", this._id, "set", _JSON_stringify([_String(name), _String(value)])));
  }
  sort() {
    unwrapBridgeJson(bridge("uspOp", this._id, "sort", "[]"));
  }
  toString() {
    return unwrapBridgeJson(bridge("uspOp", this._id, "toString", "[]")).value;
  }
  *entries() {
    const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
    for (let i = 0; i < list.length; i++) {
      yield [list[i][0], list[i][1]];
    }
  }
  *keys() {
    const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
    for (let i = 0; i < list.length; i++) {
      yield list[i][0];
    }
  }
  *values() {
    const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
    for (let i = 0; i < list.length; i++) {
      yield list[i][1];
    }
  }
  forEach(callback, thisArg) {
    if (typeof callback !== "function") {
      throw new _TypeError("callback must be a function");
    }
    const list = unwrapBridgeJson(bridge("uspOp", this._id, "__entries__", "[]")).value;
    for (let i = 0; i < list.length; i++) {
      callback.call(thisArg, list[i][1], list[i][0], this);
    }
  }
  [_Symbol.iterator]() {
    return this.entries();
  }
}

class GuestURL {
  constructor(input, base) {
    if (input === USP_INTERNAL) {
      this._id = base.urlId;
      this._searchParams = new GuestURLSearchParams(USP_INTERNAL, base.uspId);
      return;
    }
    const hasBase = base !== undefined;
    const res = unwrapBridgeJson(bridge("urlNew", _String(input), hasBase, hasBase ? _String(base) : ""));
    this._id = res.urlId;
    this._searchParams = new GuestURLSearchParams(USP_INTERNAL, res.uspId);
  }

  static canParse(input, base) {
    const hasBase = base !== undefined;
    return _Boolean(bridge("urlCanParse", _String(input), hasBase, hasBase ? _String(base) : ""));
  }

  static parse(input, base) {
    const hasBase = base !== undefined;
    const res = unwrapBridgeJson(bridge("urlParse", _String(input), hasBase, hasBase ? _String(base) : ""));
    if (!res.found) return null;
    return new GuestURL(USP_INTERNAL, res);
  }

  get href() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "href", false, "")).value;
  }
  set href(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "href", true, _String(v)));
  }
  get origin() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "origin", false, "")).value;
  }
  get protocol() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "protocol", false, "")).value;
  }
  set protocol(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "protocol", true, _String(v)));
  }
  get username() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "username", false, "")).value;
  }
  set username(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "username", true, _String(v)));
  }
  get password() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "password", false, "")).value;
  }
  set password(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "password", true, _String(v)));
  }
  get host() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "host", false, "")).value;
  }
  set host(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "host", true, _String(v)));
  }
  get hostname() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "hostname", false, "")).value;
  }
  set hostname(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "hostname", true, _String(v)));
  }
  get port() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "port", false, "")).value;
  }
  set port(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "port", true, _String(v)));
  }
  get pathname() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "pathname", false, "")).value;
  }
  set pathname(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "pathname", true, _String(v)));
  }
  get search() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "search", false, "")).value;
  }
  set search(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "search", true, _String(v)));
  }
  get hash() {
    return unwrapBridgeJson(bridge("urlProp", this._id, "hash", false, "")).value;
  }
  set hash(v) {
    unwrapBridgeJson(bridge("urlProp", this._id, "hash", true, _String(v)));
  }
  get searchParams() {
    return this._searchParams;
  }
  toString() {
    return this.href;
  }
  toJSON() {
    return this.href;
  }
}
