// Text to bytes and back. Bytes cross the bridge as base64.
import { held, hold, requireMutable } from "../call.mjs";
import { answering } from "./answer.mjs";

const textEncoder = new TextEncoder();

/** An empty target of the size that the script has room for. */
const targetOf = (size) => Buffer.alloc(Math.max(0, Number(size) || 0));

export const bytesOperations = {
  bufFromString: answering((_state, text, encoding) => ({ b64: Buffer.from(text, encoding).toString("base64") })),
  bufToString: answering((_state, b64, encoding) => ({ value: Buffer.from(b64, "base64").toString(encoding) })),
  bufByteLength: answering((_state, text, encoding) => ({ value: Buffer.byteLength(text, encoding) })),
  bufWrite: answering((_state, text, size, encoding) => {
    const target = targetOf(size);
    const written = target.write(text, 0, target.length, encoding);
    return { written, b64: target.toString("base64", 0, written) };
  }),
  bufIsEncoding: (_state, encoding) => Buffer.isEncoding(encoding),
  atob: answering((_state, text) => ({ value: atob(text) })),
  btoa: answering((_state, text) => ({ value: btoa(text) })),

  textEncode: (_state, text) => Buffer.from(String(text), "utf8").toString("base64"),
  textEncodeInto(_state, text, size) {
    const target = targetOf(size);
    const { read, written } = textEncoder.encodeInto(String(text), target);
    return JSON.stringify({ read, written, b64: target.toString("base64", 0, written) });
  },
  textDecoderNew: answering((state, label, options) => {
    requireMutable(state);
    const decoder = new TextDecoder(label, JSON.parse(options || "{}"));
    const { encoding, fatal, ignoreBOM } = decoder;
    return { id: hold(state, state.textDecoders, decoder), encoding, fatal, ignoreBOM };
  }),
  textDecoderDecode: answering((state, id, b64, stream) => {
    const decoder = held(state.textDecoders, id, "TextDecoder");
    return { value: decoder.decode(Buffer.from(b64 || "", "base64"), { stream: Boolean(stream) }) };
  }),
};
