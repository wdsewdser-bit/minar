// TextEncoder, TextDecoder, atob and btoa.
const GuestTextEncoder = class TextEncoder {
  get encoding() {
    return "utf-8";
  }
  encode(text = "") {
    return base64ToBytes(ask("bufFromString", `${text}`).b64);
  }
  encodeInto(source, destination) {
    if (typeof source !== "string") {
      throw new _TypeError('The "src" argument must be of type string');
    }
    if (!(destination instanceof _Uint8Array)) {
      throw new _TypeError('The "dest" argument must be an instance of Uint8Array');
    }
    const { read, written, b64 } = ask("textEncodeInto", source, destination.length);
    destination.set(base64ToBytes(b64));
    return { read, written };
  }
};

const GuestTextDecoder = class TextDecoder {
  #held;

  constructor(label = "utf-8", options = undefined) {
    this.#held = ask("textDecoderNew", `${label}`, _JSON_stringify(options));
  }
  get encoding() {
    return this.#held.encoding;
  }
  get fatal() {
    return this.#held.fatal;
  }
  get ignoreBOM() {
    return this.#held.ignoreBOM;
  }
  decode(input = new _Uint8Array(0), options = undefined) {
    const b64 = bytesToBase64(viewToBytes(input));
    return ask("textDecoderDecode", this.#held.id, b64, _JSON_stringify(options)).value;
  }
};

const guestAtob = (...args) => ask("atob", ...textsOf(args)).value;
const guestBtoa = (...args) => ask("btoa", ...textsOf(args)).value;
