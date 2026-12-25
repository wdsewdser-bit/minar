// TextEncoder, TextDecoder, atob and btoa.
class GuestTextEncoder {
  get encoding() {
    return "utf-8";
  }
  encode(input = "") {
    const b64 = bridge("textEncode", _String(input));
    return base64ToBytes(b64);
  }
  encodeInto(source, destination) {
    if (!(destination instanceof _Uint8Array)) {
      throw new _TypeError('The "destination" argument must be an instance of Uint8Array');
    }
    const res = _JSON_parse(bridge("textEncodeInto", _String(source), destination.length));
    const bytes = base64ToBytes(res.b64);
    destination.set(bytes, 0);
    return { read: res.read, written: res.written };
  }
}

class GuestTextDecoder {
  constructor(label = "utf-8", options = {}) {
    const opts =
      options && typeof options === "object"
        ? { fatal: _Boolean(options.fatal), ignoreBOM: _Boolean(options.ignoreBOM) }
        : {};
    const res = unwrapBridgeJson(bridge("textDecoderNew", _String(label), _JSON_stringify(opts)));
    this._id = res.id;
    this._encoding = res.encoding;
    this._fatal = res.fatal;
    this._ignoreBOM = res.ignoreBOM;
  }
  get encoding() {
    return this._encoding;
  }
  get fatal() {
    return this._fatal;
  }
  get ignoreBOM() {
    return this._ignoreBOM;
  }
  decode(input, options) {
    let b64 = "";
    if (input !== undefined) {
      b64 = bytesToBase64(viewToBytes(input));
    }
    const stream = _Boolean(options && typeof options === "object" && options.stream);
    const res = unwrapBridgeJson(bridge("textDecoderDecode", this._id, b64, stream));
    return res.value;
  }
}

function guestAtob(...args) {
  if (args.length === 0) {
    throw new _TypeError("Failed to execute 'atob': 1 argument required, but only 0 present.");
  }
  return unwrapBridgeJson(bridge("atob", _String(args[0]))).value;
}

function guestBtoa(...args) {
  if (args.length === 0) {
    throw new _TypeError("Failed to execute 'btoa': 1 argument required, but only 0 present.");
  }
  return unwrapBridgeJson(bridge("btoa", _String(args[0]))).value;
}
