// The part of node:crypto that scripts use.
import crypto from "node:crypto";
import { held, hold } from "../call.mjs";
import { answering, changing } from "./answer.mjs";
import { optionsOf } from "./bytes.mjs";

const fromBase64 = (b64) => Buffer.from(b64, "base64");
/** Text, or the bytes that it stands for. */
const contentOf = (content, isBase64) => (isBase64 ? fromBase64(content) : content);

export const cryptoOperations = {
  hashNew: changing((state, algorithm, options) => ({
    id: hold(state, crypto.createHash(algorithm, optionsOf(options))),
  })),
  hmacNew: changing((state, algorithm, key, isBase64, options) => ({
    id: hold(state, crypto.createHmac(algorithm, contentOf(key, isBase64), optionsOf(options))),
  })),
  hashUpdate: changing((state, id, data, isBase64, encoding) => {
    held(state, id).update(contentOf(data, isBase64), encoding);
  }),
  hashDigest: changing((state, id, encoding) => {
    const digest = held(state, id).digest(encoding);
    return typeof digest === "string" ? { value: digest } : { b64: digest.toString("base64") };
  }),
  hashCopy: changing((state, id, options) => ({ id: hold(state, held(state, id).copy(optionsOf(options))) })),
  subtleDigest: answering((_state, hash, b64) => ({ b64: crypto.hash(hash, fromBase64(b64), "base64") })),

  randomUUID: answering(() => ({ value: crypto.randomUUID() })),
  randomBytes: answering((_state, size) => ({ b64: crypto.randomBytes(size).toString("base64") })),
  randomInt: answering((_state, min, max) => ({ value: crypto.randomInt(min, max) })),
  timingSafeEqual: answering((_state, a, b) => ({ value: crypto.timingSafeEqual(fromBase64(a), fromBase64(b)) })),
  getHashes: answering(() => ({ value: crypto.getHashes() })),
};
