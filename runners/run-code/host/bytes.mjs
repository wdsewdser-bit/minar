// Text to bytes and back. Bytes cross the bridge as base64.
import { held, hold } from "../call.mjs";
import { answering, changing } from "./answer.mjs";

const textEncoder = new TextEncoder();

/** Room for a text: at most `size` bytes, and no more than any encoding needs for it. */
const roomFor = (text, size) => Buffer.alloc(Math.min(size, 3 * text.length));

/** Options of the script, which come as JSON. */
export const optionsOf = (json) => (json === undefined ? undefined : JSON.parse(json));

export const bytesOperations = {
  bufFromString: answering((_state, text, encoding) => ({ b64: Buffer.from(text, encoding).toString("base64") })),
  bufToString: answering((_state, b64, encoding) => ({ value: Buffer.from(b64, "base64").toString(encoding) })),
  bufByteLength: answering((_state, text, encoding) => ({ value: Buffer.byteLength(text, encoding) })),
  bufWrite: answering((_state, text, size, encoding) => {
    const room = roomFor(text, size);
    const written = room.write(text, encoding);
    return { written, b64: room.toString("base64", 0, written) };
  }),
  bufIsEncoding: (_state, encoding) => Buffer.isEncoding(encoding),
  atob: answering((_state, ...args) => ({ value: atob(...args) })),
  btoa: answering((_state, ...args) => ({ value: btoa(...args) })),

  textEncodeInto: answering((_state, text, size) => {
    const room = roomFor(text, size);
    const { read, written } = textEncoder.encodeInto(text, room);
    return { read, written, b64: room.toString("base64", 0, written) };
  }),
  textDecoderNew: changing((state, label, options) => {
    const decoder = new TextDecoder(label, optionsOf(options));
    const { encoding, fatal, ignoreBOM } = decoder;
    return { id: hold(state, decoder), encoding, fatal, ignoreBOM };
  }),
  textDecoderDecode: answering((state, id, b64, options) => ({
    value: held(state, id).decode(Buffer.from(b64, "base64"), optionsOf(options)),
  })),
};
