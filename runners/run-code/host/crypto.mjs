// The part of node:crypto that scripts use.
import crypto from "node:crypto";
import { held, hold, requireMutable } from "../call.mjs";
import { answering } from "./answer.mjs";

const CHANGES = new Set(["createHash", "createHmac", "update", "digest", "copy"]);

const fromBase64 = (b64) => Buffer.from(b64 || "", "base64");
const hashOf = (state, id) => held(state.cryptoObjs, id, "crypto Hash/Hmac");
const holdHash = (state, hash) => ({ id: hold(state, state.cryptoObjs, hash) });

const operations = new Map(
  Object.entries({
    createHash: (state, algorithm) => holdHash(state, crypto.createHash(algorithm)),
    createHmac: (state, algorithm, key, isB64) =>
      holdHash(state, crypto.createHmac(algorithm, isB64 ? fromBase64(key) : key)),
    update(state, id, data, options) {
      const { isB64, enc } = JSON.parse(options || "{}");
      hashOf(state, id).update(isB64 ? fromBase64(data) : data, enc);
      return {};
    },
    digest(state, id, encoding) {
      const isB64 = encoding === undefined;
      return { isB64, value: hashOf(state, id).digest(isB64 ? "base64" : encoding) };
    },
    copy: (state, id) => holdHash(state, hashOf(state, id).copy()),
    randomUUID: () => ({ value: crypto.randomUUID() }),
    randomBytes: (_state, size) => ({ b64: crypto.randomBytes(size).toString("base64") }),
    randomInt: (_state, min, hasMax, max) => ({ value: hasMax ? crypto.randomInt(min, max) : crypto.randomInt(min) }),
    timingSafeEqual: (_state, a, b) => ({ value: crypto.timingSafeEqual(fromBase64(a), fromBase64(b)) }),
    getHashes: () => ({ value: crypto.getHashes() }),
    subtleDigest: (_state, algorithm, b64) => ({
      b64: crypto.createHash(algorithm).update(fromBase64(b64)).digest("base64"),
    }),
  }),
);

export const cryptoOperations = {
  cryptoOp: answering((state, name, ...args) => {
    if (CHANGES.has(name)) requireMutable(state);
    const run = operations.get(name);
    if (!run) throw new TypeError(`Unknown crypto operation: ${name}`);
    return run(state, ...args);
  }),
};
